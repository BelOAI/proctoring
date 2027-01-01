#!/usr/bin/env bash
set -euo pipefail

log_file=$(mktemp "${TMPDIR:-/tmp}/proctoring-tauri-dmg.XXXXXX")
trap 'rm -f "$log_file"' EXIT

for attempt in 1 2 3; do
  : > "$log_file"
  if npx tauri build "$@" 2>&1 | tee "$log_file"; then
    exit 0
  fi

  if ! grep -Fq -e "hdiutil: couldn't eject" -e "hdiutil: create failed - Resource busy" "$log_file"; then
    exit 1
  fi

  while IFS= read -r disk; do
    [[ -z "$disk" ]] || hdiutil detach -force "/dev/$disk" || true
  done < <(sed -nE 's/.*hdiutil: couldn.t eject "(disk[0-9]+)".*/\1/p' "$log_file" | sort -u)

  if [[ "$attempt" -lt 3 ]]; then
    echo "DMG packaging attempt $attempt hit a busy temporary image; retrying" >&2
    sleep 5
  fi
done

echo "DMG packaging failed after three attempts" >&2
exit 1
