#!/usr/bin/env bash
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]
export FMP4_E2E_REPO="$GITHUB_WORKSPACE" FMP4_E2E_KEY_DIR="$RUNNER_TEMP/progressive-keys"
export FMP4_E2E_REPORT_DIR="$RUNNER_TEMP/progressive"
mkdir -p "$FMP4_E2E_REPORT_DIR"
python3 scripts/synthetic_control_load.py prepare --key-dir "$FMP4_E2E_KEY_DIR"
stack=(docker compose -p progressive -f scripts/fmp4_linux_e2e_compose.yml)
trap '"${stack[@]}" down --volumes --remove-orphans' EXIT
"${stack[@]}" up -d server
curl --retry 45 --retry-delay 2 --retry-all-errors --max-time 5 -fsS http://127.0.0.1:18080/readyz
"${stack[@]}" run --rm --no-deps -e GITHUB_SHA --entrypoint sh control-load -ec '
    apt-get update -qq
    apt-get install -y --no-install-recommends ffmpeg openssl >/dev/null
    python /workspace/scripts/ci_progressive_upload.py
'
