#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
recordings=${1:-5000}
viewers=${2:-50}
[[ "$recordings" =~ ^[0-9]+$ && "$viewers" =~ ^[0-9]+$ ]]
(( recordings >= 1 && recordings <= 5000 && viewers >= 1 && viewers <= 50 && viewers <= recordings ))
export MEDIA_VALIDATION_WORKERS=${MEDIA_VALIDATION_WORKERS:-1}
[[ "$MEDIA_VALIDATION_WORKERS" =~ ^(1|2|4)$ ]]
export FMP4_E2E_REPO="$PWD" FMP4_E2E_API_PORT=${FMP4_E2E_API_PORT:-28481}
mkdir -p target/qualification/live-archive-bench
report=$(mktemp -d "$PWD/target/qualification/live-archive-bench/run-XXXXXX")
export MEDIA_VALIDATION_WORKERS=${MEDIA_VALIDATION_WORKERS:-1}
[[ "$MEDIA_VALIDATION_WORKERS" =~ ^(1|2|4)$ ]]
export FMP4_E2E_REPORT_DIR="$report"
export FMP4_E2E_KEY_DIR="$report/keys"
mkdir "$FMP4_E2E_KEY_DIR"
project="proctoring-scale-$(basename "$report" | tr '[:upper:]' '[:lower:]')"
compose() { docker compose --project-name "$project" -f scripts/live_view_linux_e2e_compose.yml -f scripts/live-archive-bench/limits.yml "$@"; }
sample_queue() {
  compose exec -T postgres psql -U proctoring -XAt -F, -c "
    SELECT extract(epoch from clock_timestamp()), count(*),
      count(*) FILTER (WHERE media_validation_status='pending'),
      count(*) FILTER (WHERE media_validation_status='valid'),
      count(*) FILTER (WHERE media_validation_status IN ('invalid','unavailable'))
    FROM evidence_objects WHERE state='verified'" >> "$report/queue.csv"
}
cleanup() {
  if [[ -n "${sampler:-}" ]]; then
    kill "$sampler" 2>/dev/null || true
    wait "$sampler" 2>/dev/null || true
    sample_queue || true
  fi
  compose logs --no-color server postgres livekit > "$report/services.log" 2>&1 || true
  compose down --volumes --remove-orphans || true
  rm -f "$FMP4_E2E_KEY_DIR/synthetic-oidc-private.pem" "$FMP4_E2E_KEY_DIR/synthetic-jwks.json"
  rmdir "$FMP4_E2E_KEY_DIR" || true
  echo "Reports: $report"
}
trap cleanup EXIT
python3 scripts/synthetic_control_load.py prepare --key-dir "$FMP4_E2E_KEY_DIR" >/dev/null
export BENCH_SOURCE_SHA
BENCH_SOURCE_SHA=$(git rev-parse HEAD)
docker build -t proctoring-qualification/live-smoke:local scripts/live-archive-bench/image
docker info --format '{"cpus":{{.NCPU}},"memory_bytes":{{.MemTotal}}}' > "$report/docker-resources.json"
docker image inspect proctoring-ci/server:candidate | python3 -c 'import json,sys; item=json.load(sys.stdin)[0]; print(json.dumps({"image_id":item.get("Id"),"architecture":item.get("Architecture"),"source_sha":(item.get("Config",{}).get("Labels") or {}).get("org.opencontainers.image.revision")}))' > "$report/server-image.json"
compose up -d --wait postgres redis s3 oidc livekit server
echo 'epoch,verified,pending,valid,failed' > "$report/queue.csv"
(while true; do sample_queue || true; sleep 10; done) &
sampler=$!
docker run --rm --cpus 3 --memory 4g --network "${project}_default" -e MEDIA_VALIDATION_WORKERS \
  -e BENCH_SESSIONS="$recordings" -e BENCH_VIEWERS="$viewers" -e BENCH_RENEW=1 -e BENCH_SOURCE_SHA \
  -v "$PWD:/workspace:ro" -v "$FMP4_E2E_KEY_DIR:/keys:ro" -v "$report:/reports" \
  proctoring-qualification/live-smoke:local python /workspace/scripts/live-archive-bench/mixed_scale.py \
  > "$report/runner.log" 2>&1
