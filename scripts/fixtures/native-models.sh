#!/usr/bin/env bash
# Called from the repository root by the Ubuntu x64 native fixture job.
set -euo pipefail
work="$(mktemp -d "${RUNNER_TEMP:?}/native-models.XXXXXXXX")"
trap 'rm -rf -- "$work"' EXIT

python -m venv "$work/venv"
python_bin="$work/venv/bin/python"
"$python_bin" -m pip install --only-binary=:all: --require-hashes \
  -r scripts/fixtures/requirements-linux-x64.txt

# Exercise the gaze ABI without downloading a production model.
cc -std=c11 -shared -fPIC -O2 crates/analysis-runtime/native/mediapipe/test_gaze_adapter.c \
  -o "$work/gaze.so"
printf '\052' > "$work/gaze.model"

# Load only the CPU shared library from the hash-checked wheel.
runtime="$("$python_bin" - <<'PY'
from importlib.metadata import distribution
dist = distribution("onnxruntime")
print(dist.locate_file(f"onnxruntime/capi/libonnxruntime.so.{dist.version}"))
PY
)"
test -f "$runtime"
"$python_bin" scripts/models/build_overlap_test_graph.py "$work/overlap.onnx"

# A high-contrast frame contains both the allowed rule and unapproved text.
ffmpeg -nostdin -hide_banner -loglevel error -f lavfi -i color=white:s=1280x240 \
  -vf 'drawtext=fontfile=/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf:text=SYNTHETIC PRIVATE:fontsize=80:fontcolor=black:x=(w-text_w)/2:y=(h-text_h)/2' \
  -frames:v 1 -pix_fmt rgb24 -c:v ppm -f image2 -update 1 "$work/frame.ppm"

# The native backends independently verify these digests when opening files.
digest() { sha256sum "$1" | cut -d' ' -f1; }
export PROCTORING_GAZE_MODEL_ID=synthetic-landmarks PROCTORING_GAZE_MODEL_VERSION=1
export PROCTORING_GAZE_LIBRARY_PATH="$work/gaze.so" PROCTORING_GAZE_MODEL_PATH="$work/gaze.model"
export PROCTORING_GAZE_LIBRARY_SHA256="$(digest "$PROCTORING_GAZE_LIBRARY_PATH")"
export PROCTORING_GAZE_MODEL_SHA256="$(digest "$PROCTORING_GAZE_MODEL_PATH")"
export PROCTORING_ONNXRUNTIME_LIBRARY="$runtime"
export PROCTORING_ONNXRUNTIME_LIBRARY_SHA256="$(digest "$runtime")"
export PROCTORING_SPEECH_OVERLAP_MODEL_ID=synthetic-frame-mean PROCTORING_SPEECH_OVERLAP_MODEL_VERSION=1
export PROCTORING_SPEECH_OVERLAP_MODEL_CONTRACT=overlap-probability-20ms-v1
export PROCTORING_SPEECH_OVERLAP_MODEL_PATH="$work/overlap.onnx"
export PROCTORING_SPEECH_OVERLAP_MODEL_SHA256="$(digest "$PROCTORING_SPEECH_OVERLAP_MODEL_PATH")"
export TESSDATA_PREFIX=/usr/share/tesseract-ocr/5/tessdata
export TESSERACT_LIBRARY=/usr/lib/x86_64-linux-gnu/libtesseract.so.5
export PROCTORING_RECOVERY_OCR_LANGUAGES=eng PROCTORING_OCR_RULES=41=synthetic
export PROCTORING_TEST_PPM="$work/frame.ppm"

# Cargo exits successfully on zero matches. Require both a named success and
# the exact execution count to catch disabled features or renamed tests.
run_fixture() {
  local name="$1"
  shift
  cargo test --locked --color never "$@" -- --ignored --exact "$name" \
    --test-threads=1 --format pretty --color never | tee "$work/result.log"
  grep -Fxq "test $name ... ok" "$work/result.log"
  grep -Fq 'test result: ok. 1 passed; 0 failed; 0 ignored;' "$work/result.log"
  printf -- '- Passed `%s`\n' "$name" >> "$GITHUB_STEP_SUMMARY"
}

runtime_tests=(-p proctoring-analysis-runtime --features native-speech-onnx --lib)
run_fixture gaze::tests::native_gaze_adapter_delivers_transient_features "${runtime_tests[@]}"
run_fixture speech_overlap::tests::native_onnx_contract_runs_synthetic_waveform "${runtime_tests[@]}"
# A valid graph with a different input name must fail even with its matching hash.
"$python_bin" - "$work" <<'PY'
from pathlib import Path
import sys
import onnx
root = Path(sys.argv[1])
original = (root / "overlap.onnx").read_bytes()
(root / "corrupt.onnx").write_bytes(original + b"damage")
changed = original.replace(b"waveform", b"metadata")
onnx.checker.check_model(onnx.load_from_string(changed))
(root / "incompatible.onnx").write_bytes(changed)
PY
printf 'bad' > "$work/corrupt.model"
printf 'wrong format' > "$work/incompatible.model"
for scenario in disabled missing corrupt incompatible; do
  (
    export PROCTORING_FIXTURE_CASE="$scenario"
    export PROCTORING_SPEECH_OVERLAP_MODEL_PATH="$work/$scenario.onnx"
    export PROCTORING_GAZE_MODEL_PATH="$work/$scenario.model"
    case "$scenario" in
      disabled) unset PROCTORING_SPEECH_OVERLAP_MODEL_PATH PROCTORING_GAZE_MODEL_PATH ;;
      incompatible)
        export PROCTORING_SPEECH_OVERLAP_MODEL_SHA256="$(digest "$work/incompatible.onnx")"
        export PROCTORING_GAZE_MODEL_SHA256="$(digest "$work/incompatible.model")"
        ;;
    esac
    run_fixture gaze::tests::native_gaze_rejects_bad_models_without_features "${runtime_tests[@]}"
    run_fixture speech_overlap::tests::native_onnx_rejects_invalid_inputs_without_a_detection "${runtime_tests[@]}"
    echo "Checked model failure: $scenario" >> "$GITHUB_STEP_SUMMARY"
  )
done
run_fixture recovery::tests::native_ocr_returns_only_approved_ids \
  -p proctoring-analysis-worker --bin proctoring-analysis-worker
PROCTORING_RECOVERY_OCR_LANGUAGES=zzz run_fixture recovery::tests::missing_recovery_models_emit_no_observations \
  -p proctoring-analysis-worker --bin proctoring-analysis-worker
