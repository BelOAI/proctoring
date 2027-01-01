#!/usr/bin/env bash
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]
export FMP4_E2E_REPO="$GITHUB_WORKSPACE" FMP4_E2E_KEY_DIR="$RUNNER_TEMP/progressive-keys"
export FMP4_E2E_REPORT_DIR="$RUNNER_TEMP/progressive"
mkdir "$FMP4_E2E_REPORT_DIR"
python3 scripts/synthetic_control_load.py prepare --key-dir "$FMP4_E2E_KEY_DIR"
stack=(docker compose -p progressive -f scripts/fmp4_linux_e2e_compose.yml)
client="progressive-client-$GITHUB_RUN_ID"
cleanup() {
  docker rm --force "$client" >/dev/null 2>&1 || true
  "${stack[@]}" down --volumes --remove-orphans
}
trap cleanup EXIT
"${stack[@]}" up -d server
curl --retry 45 --retry-delay 2 --retry-all-errors --max-time 5 -fsS http://127.0.0.1:18080/readyz

# The second client gets its own network namespace. Only its adapter is
# disconnected. The control client, API, database and bucket stay online.
command='
    apt-get update -qq
    apt-get install -y --no-install-recommends ffmpeg openssl >/dev/null
    python /workspace/scripts/ci_progressive_upload.py
'
"${stack[@]}" run --rm --no-deps -e GITHUB_SHA --entrypoint sh control-load -ec "$command" &
clean_pid=$!
docker run --name "$client" --network progressive_default -e GITHUB_SHA -e DISRUPTED=1 \
  -v "$FMP4_E2E_REPO:/workspace:ro" -v "$FMP4_E2E_KEY_DIR:/keys:ro" \
  -v "$FMP4_E2E_REPORT_DIR:/reports" python:3.12-slim sh -ec "$command" &
disrupted_pid=$!

wait_marker() {
  for attempt in $(seq 1 "$2"); do
    [[ -e "$FMP4_E2E_REPORT_DIR/$1" ]] && return 0
    kill -0 "$disrupted_pid" || return 1
    sleep 1
  done
  echo "Timed out waiting for $1" >&2
  return 1
}
wait_marker disconnect-request 360
docker network disconnect progressive_default "$client"
touch "$FMP4_E2E_REPORT_DIR/offline"
wait_marker reconnect-request 100
docker network connect progressive_default "$client"
touch "$FMP4_E2E_REPORT_DIR/online"
wait "$disrupted_pid"
wait "$clean_pid"
