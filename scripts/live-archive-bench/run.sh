#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
recordings=${1:-4}
viewers=${2:-1}
[[ "$recordings" =~ ^[0-9]+$ && "$viewers" =~ ^[0-9]+$ ]]
(( recordings >= 1 && recordings <= 5000 && viewers >= 1 && viewers <= 50 && viewers <= recordings ))
export MEDIA_VALIDATION_WORKERS=${MEDIA_VALIDATION_WORKERS:-1}
[[ "$MEDIA_VALIDATION_WORKERS" =~ ^(1|2|4)$ ]]
export FMP4_E2E_REPO="$PWD" FMP4_E2E_API_PORT=${FMP4_E2E_API_PORT:-28481}
mkdir -p target/qualification/live-archive-bench
report=${BENCH_REPORT:-$(mktemp -d "$PWD/target/qualification/live-archive-bench/run-XXXXXX")}
[[ "$(dirname "$report")" == "$PWD/target/qualification/live-archive-bench" && "$(basename "$report")" =~ ^run-[a-zA-Z0-9_-]+$ && ! -L "$report" ]]
if [[ -n "${GITHUB_ACTIONS:-}" ]]; then
  (( recordings <= 4 && viewers <= 1 && ${BENCH_BATCHES:-3} == 3 ))
fi
export BENCH_ANALYSIS=${BENCH_ANALYSIS:-on}
[[ "$BENCH_ANALYSIS" =~ ^(none|off|on)$ ]]
files=(-f scripts/live_view_linux_e2e_compose.yml -f scripts/live-archive-bench/limits.yml)
if [[ "$BENCH_ANALYSIS" != none ]]; then
  files+=(-f scripts/live-archive-bench/analysis.yml)
fi
driver=mixed_scale
export BENCH_WORKERS=2 BENCH_OBJECTS=6
drain_attempts=360
if [[ -n "${BENCH_BATCHES:-}" ]]; then
  [[ "$BENCH_BATCHES" =~ ^(3|240)$ && "$BENCH_ANALYSIS" == on && "$BENCH_SHARD" =~ ^([0-9]|1[0-5])$ ]]
  files+=(-f scripts/live-archive-bench/soak.yml)
  driver=soak
  export BENCH_WORKERS=4 BENCH_OBJECTS=$((3 * BENCH_BATCHES))
  drain_attempts=1440
fi
export FMP4_E2E_REPORT_DIR="$report"
export FMP4_E2E_KEY_DIR="$report/keys"
mkdir "$FMP4_E2E_KEY_DIR"
project="proctoring-scale-$(basename "$report" | tr '[:upper:]' '[:lower:]')"
compose() { docker compose --project-name "$project" "${files[@]}" "$@"; }
sample_queue() {
  compose exec -T postgres psql -U proctoring -XAt -F, -v ON_ERROR_STOP=1 \
    < scripts/live-archive-bench/queues.sql >> "$report/queue.csv"
}
cleanup() {
  docker rm -f "$project-client" >/dev/null 2>&1 || true
  if [[ -n "${sampler:-}" ]]; then
    kill "$sampler" 2>/dev/null || true
    wait "$sampler" 2>/dev/null || true
    sample_queue || true
  fi
  compose logs --no-color > "$report/services.log" 2>&1 || true
  compose down --volumes --remove-orphans || true
  rm -f "$FMP4_E2E_KEY_DIR/synthetic-oidc-private.pem" "$FMP4_E2E_KEY_DIR/synthetic-jwks.json"
  rmdir "$FMP4_E2E_KEY_DIR" || true
  echo "Reports: $report"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
python3 scripts/synthetic_control_load.py prepare --key-dir "$FMP4_E2E_KEY_DIR" >/dev/null
export BENCH_SOURCE_SHA
BENCH_SOURCE_SHA=${BENCH_RELEASE_SHA:-$(git rev-parse HEAD)}
if [[ $driver == soak ]]; then
  docker run --rm --network none --user "$(id -u):$(id -g)" --entrypoint /bin/sh \
    -v "$report:/reports" -v "$PWD/scripts/live-archive-bench/fixtures.sh:/fixtures.sh:ro" \
    proctoring-ci/server:candidate /fixtures.sh /reports
fi
docker info --format '{"cpus":{{.NCPU}},"memory_bytes":{{.MemTotal}}}' > "$report/docker-resources.json"
docker image inspect proctoring-ci/server:candidate | python3 -c 'import json,sys; item=json.load(sys.stdin)[0]; print(json.dumps({"image_id":item.get("Id"),"architecture":item.get("Architecture"),"source_sha":(item.get("Config",{}).get("Labels") or {}).get("org.opencontainers.image.revision")}))' > "$report/server-image.json"
if [[ "$BENCH_ANALYSIS" != none ]]; then
  compose up -d --wait s3
  compose exec -T s3 curl --silent --show-error --fail --retry 10 --retry-connrefused --retry-delay 2 \
    --aws-sigv4 aws:amz:us-east-1:s3 -u e2e-access-key:e2e-only-secret-key \
    -X PUT http://127.0.0.1:9000/proctoring-e2e
fi
compose up -d --wait postgres redis s3 oidc livekit server
network="${project}_default"
if [[ "$BENCH_ANALYSIS" != none ]]; then
  network="container:$(compose ps -q s3)"
  compose up -d --no-deps --scale "analysis=$BENCH_WORKERS" analysis
  docker image inspect proctoring-ci/analysis-worker:candidate --format '{{json .Id}}' > "$report/worker-image.json"
fi
echo 'epoch,verified,pending,valid,failed,jobs_pending,jobs_complete,dead_letter,windows,ocr,retried,manifests,deadlocks' > "$report/queue.csv"
(
  while true; do
    sample_queue || true
    if [[ "$BENCH_ANALYSIS" != none ]]; then
      ids=$(compose ps -q)
      [[ -n "$ids" ]] && docker stats --no-stream --format "{{.Name}},{{.CPUPerc}},{{.MemUsage}}" $ids | \
        awk -v now="$(date +%s)" '{print now "," $0}' >> "$report/resources.csv" || true
    fi
    sleep 8
  done
) &
sampler=$!
rc=0
docker run --rm --name "$project-client" --cpus 3 --memory 4g --network "$network" -e MEDIA_VALIDATION_WORKERS -e BENCH_ANALYSIS \
  -e BENCH_BATCHES -e BENCH_SHARD -e BENCH_SESSIONS="$recordings" -e BENCH_VIEWERS="$viewers" -e BENCH_RENEW=1 -e BENCH_SOURCE_SHA \
  -v "$PWD:/workspace:ro" -v "$FMP4_E2E_KEY_DIR:/keys:ro" -v "$report:/reports" \
  proctoring-qualification/live-smoke:local python /workspace/scripts/live-archive-bench/"$driver".py \
  > "$report/runner.log" 2>&1 || rc=$?
if [[ -f "$report/mixed-smoke.json" ]]; then
  python3 - "$report/mixed-smoke.json" <<'PYTHON'
import json, sys
data = json.load(open(sys.argv[1]))
print({k:v for k,v in data.items() if k not in ("completed_sessions","failures")})
print(data.get("failures",[])[:5])
PYTHON
fi
if [[ "$BENCH_ANALYSIS" != none && -f "$report/foreground.json" ]]; then
  for ((attempt=1; attempt<=drain_attempts; attempt++)); do
    sample_queue
    if python3 scripts/live-archive-bench/drain.py "$report" "$recordings" "$BENCH_ANALYSIS"; then
      if [[ $driver == soak ]]; then
        compose exec -T postgres psql -U proctoring -XAt -F, -v ON_ERROR_STOP=1 -v batches="$BENCH_BATCHES" \
          < scripts/live-archive-bench/reconcile.sql > "$report/database.csv"
      fi
      exit "$rc"
    elif [[ $? != 2 ]]; then
      exit 1
    fi
    sleep 5
  done
  echo "Analysis did not finish in the observation window" >&2
  exit 1
fi
exit "$rc"
