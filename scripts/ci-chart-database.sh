#!/usr/bin/env bash
# Exercise the private PostgreSQL fixture and the deployed queue worker.
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]
[[ "$(kubectl config current-context)" == kind-proctoring-chart-smoke ]]
database() {
  kubectl exec -i --namespace proctoring-dependencies proctoring-postgres-0 -- \
    psql -XAtq -v ON_ERROR_STOP=1 -U postgres -d "$1"
}

# Compare every applied SQLx version, success flag and SHA-384 against the
# checked-out SQL, including the separate host entitlement migration history.
check_migrations() {
  local db="$1" directory="$2" file version
  for file in "$directory"/*.sql; do
    version="${file##*/}"
    printf '%d|t|%s\n' "$((10#${version%%_*}))" "$(sha384sum "$file" | cut -d' ' -f1)"
  done > "$RUNNER_TEMP/$db-expected.txt"
  database "$db" <<'SQL' | diff -u "$RUNNER_TEMP/$db-expected.txt" -
SELECT version, success, encode(checksum, 'hex') FROM _sqlx_migrations ORDER BY version;
SQL
}
check_migrations proctoring services/server/migrations
check_migrations platform_entitlements services/platform-entitlements/migrations

database platform_entitlements <<'SQL'
SET ROLE entitlement_runtime;
SELECT count(*) FROM platform_proctoring_eligibility;
DO $$
BEGIN
  IF has_schema_privilege(current_user, 'public', 'CREATE')
    OR has_table_privilege(current_user, 'platform_proctoring_eligibility', 'INSERT, UPDATE, DELETE')
  THEN RAISE EXCEPTION 'entitlement runtime must have read-only access';
  END IF;
END $$;
SQL

# Retry one expired lease. The task contains no participant media. The API
# and worker must release the expired credential, finish the second attempt
# and leave exactly the same terminal row after the Helm upgrade and rollback.
if [[ ${1:-} != --after-rollback ]]; then
  database proctoring <<'SQL'
BEGIN;
WITH fixture AS (
  INSERT INTO sessions(id,subject,entitlement_id,collection_id,status,scopes,
      capture_policy_version,recording_deadline,upload_deadline,retention_deadline,
      credential_hash,capture_status,storage_status,media_validation_status,last_sequence)
  VALUES (gen_random_uuid(),'chart-smoke','synthetic',gen_random_uuid(),'completed',
      ARRAY['record'],1,now()-interval '8 days',now()-interval '1 day',
      now()+interval '21 days','synthetic','complete','complete','complete',1)
  RETURNING id,collection_id
), gap AS (
  INSERT INTO session_events(session_id,sequence,event_id,event_type,occurred_at,payload)
  SELECT id,1,gen_random_uuid(),'capture.coverage_gap',now(),
    '{"sourceId":"display:synthetic","startedAtMs":1,"endedAtMs":1001,"state":"gap","reason":"synthetic interruption"}'::jsonb
  FROM fixture
), manifest AS (
  -- Analysis reads require a committed manifest with a positive timeline,
  -- even when a capture gap covers the entire session.
  SELECT id,gen_random_uuid() AS manifest_id,
    '[{"ended_at_ms":1001,"source_id":"display:synthetic","started_at_ms":1,"state":"gap"}]' AS coverage
  FROM fixture
), committed AS (
  INSERT INTO session_manifests(session_id,manifest_id,object_ids,coverage,final_event_sequence,sha256,duration_ms)
  SELECT id,manifest_id,'{}'::uuid[],coverage::jsonb,1,
    encode(sha256(convert_to(format(
      '{"coverage":%s,"expected_object_ids":[],"final_event_sequence":1,"manifest_id":"%s"}',
      coverage,manifest_id),'UTF8')),'hex'),1001
  FROM manifest
), expired AS (
  INSERT INTO analysis_jobs(id,session_id,collection_id,profile_version,state,
      attempt_count,worker_id,lease_expires_at)
  SELECT gen_random_uuid(),id,collection_id,1,'leased',1,gen_random_uuid(),now()-interval '1 minute'
  FROM fixture RETURNING id, worker_id
)
INSERT INTO analysis_task_credentials(token_hash,job_id,worker_id,expires_at)
SELECT 'synthetic-old-task',id,worker_id,now()+interval '1 hour' FROM expired;
COMMIT;
SQL
fi
for _ in {1..30}; do
  state="$(database proctoring <<'SQL'
SELECT id,state,attempt_count,(SELECT count(*) FROM analysis_task_credentials) FROM analysis_jobs;
SQL
)"
  if [[ "$state" =~ ^[0-9a-f-]{36}\|complete\|2\|0$ ]]; then
    if [[ ${1:-} == --after-rollback ]]; then
      printf '%s\n' "$state" | diff -u "$RUNNER_TEMP/chart-smoke/job.txt" -
    else
      printf '%s\n' "$state" > "$RUNNER_TEMP/chart-smoke/job.txt"
    fi
    echo "Both migration histories match and the worker completed the retried job exactly once."
    exit 0
  fi
  sleep 2
done
echo "Unexpected analysis job state: $state" >&2
exit 1
