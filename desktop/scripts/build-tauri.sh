#!/usr/bin/env bash
set -euo pipefail

channel="${1:-}"
shift || true
if [[ "$channel" != "staging" && "$channel" != "stable" ]]; then
  echo "Usage: npm run build:tauri -- <staging|stable> [tauri build options...]" >&2
  exit 2
fi

export PROCTORING_UPDATE_CHANNEL="$channel"
if [[ -z "${TAURI_SIGNING_PRIVATE_KEY:-}" ]]; then
  echo "TAURI_SIGNING_PRIVATE_KEY is required to create signed update bundles." >&2
  exit 2
fi
generated_config="src-tauri/tauri.updater.generated.json"
trap 'rm -f "$generated_config"' EXIT
python3 scripts/generate-updater-config.py "$channel"

# Apply channel and verification settings after host branding overlays.
npx tauri build "$@" --config "$generated_config"
