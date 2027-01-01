#!/usr/bin/env bash
# Exercise the exact runtime used by the deployment, without network or root access.
set -euo pipefail
component=${1:?service name required}
image=${2:?image ID or digest required}
test "$(docker image inspect --format '{{.Config.User}}' "$image")" = "10001:10001"
run=(docker run --rm --read-only --network none --cap-drop ALL --security-opt no-new-privileges)
case "$component" in
  server)
    # Exercise the archive benchmark's actual generator on every candidate.
    "${run[@]}" --entrypoint /bin/sh --tmpfs /reports:rw,noexec,nosuid,size=16m,mode=1777 \
      -v "$PWD/scripts/live-archive-bench/fixtures.sh:/fixtures.sh:ro" "$image" /fixtures.sh /reports
    for stream in audio video; do
      "${run[@]}" --entrypoint ffprobe -v "$PWD/crates/contracts/tests/fixtures:/fixtures:ro" "$image" \
        -v quiet -protocol_whitelist file -f mov -enable_drefs 0 -max_alloc 16777216 \
        -probesize 4194304 -analyzeduration 5000000 -max_streams 32 \
        -show_entries format=format_name:stream=codec_type -of json "/fixtures/fmp4-$stream.mp4" \
        | jq -e --arg stream "$stream" '.streams[0].codec_type == $stream and (.format.format_name | contains("mp4"))'
    done
    ;;
  analysis-worker)
    # The minimal image provides the glibc loader directly, without an ldd script.
    libraries=$("${run[@]}" --entrypoint /lib64/ld-linux-x86-64.so.2 "$image" \
      --list /usr/local/bin/proctoring-analysis-worker)
    printf '%s\n' "$libraries"
    for so in libavcodec.so.63 libavformat.so.63 libavutil.so.61 libswresample.so.7; do
      grep -Fq "$so => /" <<< "$libraries"
    done
    "${run[@]}" --tmpfs /tmp:rw,noexec,nosuid,size=32m "$image" --self-test \
      | tee "$RUNNER_TEMP/analysis-worker-self-test.json" \
      | jq -e '.result == "pass" and .audio_decode == "pass" and .ocr_runtime == "pass"
          and .model_status == "model_unavailable"
          and (.libavcodec | startswith("libavcodec-63.")) and (.libavformat | startswith("libavformat-63."))'
    ;;
  *) echo "Unexpected media service $component" >&2; exit 1 ;;
esac
