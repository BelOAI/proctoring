#!/usr/bin/env bash
set -euo pipefail

log_file=$(mktemp "${TMPDIR:-/tmp}/proctoring-tauri-linux.XXXXXX")
trap 'rm -f "$log_file"' EXIT

for attempt in 1 2 3; do
  : > "$log_file"
  if npx tauri build "$@" 2>&1 | tee "$log_file"; then
    exit 0
  fi

  if ! grep -Fq "hash mismatch of downloaded file" "$log_file"; then
    exit 1
  fi

  if [[ "$attempt" -lt 3 ]]; then
    echo "Linux bundle attempt $attempt received a mismatched external asset; retrying" >&2
    sleep 10
  fi
done

echo "Linux bundling failed after three asset download attempts" >&2
exit 1
