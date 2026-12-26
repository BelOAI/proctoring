#!/usr/bin/env bash
# Run the two Rust test suites against fresh, isolated Docker databases.
set -euo pipefail
cd "$(dirname "$0")/.."
container=""
cleanup() {
  if [[ -n "$container" ]]; then
    docker stop -t 10 "$container" >/dev/null
  fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM
export POSTGRES_PASSWORD
POSTGRES_PASSWORD="$(openssl rand -hex 24)"
container="$(docker run --rm --detach --publish 127.0.0.1::5432 \
  --tmpfs /var/lib/postgresql/data:rw,size=512m \
  --env POSTGRES_PASSWORD --env POSTGRES_DB=proctor_test postgres:16-alpine)"
for attempt in {1..60}; do
  if docker exec "$container" pg_isready -h 127.0.0.1 -U postgres -d proctor_test >/dev/null; then
    break
  fi
  if [[ "$attempt" == 60 ]]; then
    echo "Docker PostgreSQL did not become ready" >&2
    exit 1
  fi
  sleep 1
done
docker exec "$container" createdb -U postgres entitlement_test
port="$(docker port "$container" 5432/tcp)"
[[ "$port" =~ ^127\.0\.0\.1:[0-9]+$ ]]
export DATABASE_URL="postgres://postgres:$POSTGRES_PASSWORD@$port/proctor_test?sslmode=disable"
export PLATFORM_ENTITLEMENTS_TEST_DATABASE_URL="postgres://postgres:$POSTGRES_PASSWORD@$port/entitlement_test?sslmode=disable"
unset POSTGRES_PASSWORD
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
cargo test --workspace --locked -- --test-threads=1
cargo test --manifest-path services/platform-entitlements/Cargo.toml --locked
for db in proctor_test entitlement_test; do
  applied="$(docker exec "$container" psql -XAt -v ON_ERROR_STOP=1 -U postgres -d "$db" \
    -c 'SELECT count(*) FROM _sqlx_migrations WHERE success')"
  migrations=services/server/migrations
  if [[ "$db" == entitlement_test ]]; then migrations=services/platform-entitlements/migrations; fi
  files=("$migrations"/*.sql)
  [[ "$applied" -eq "${#files[@]}" ]] || exit 1
  echo "$db verified $applied migrations"
done
