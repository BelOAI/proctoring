# Operate and recover

Use this task to monitor the API, plan network access, and validate recovery
without touching production data.

## Network paths

Allow the required paths for enabled workflows. Substitute your provider's
ports and policies where they differ.

| Source | Destination | Path | Why it is needed |
| --- | --- | --- | --- |
| Desktop | OIDC discovery, authorization, and token endpoints | Egress TCP 443 | Participant and reviewer sign-in. |
| API and migration Job | PostgreSQL | Egress TCP 5432 or provider port | Durable API operations and schema migrations. Keep DDL credentials on the migration Job. |
| API | OIDC JWKS endpoint | Egress TCP 443 | Validate signed access tokens. |
| API | S3-compatible object endpoint | Egress TCP 443 | Sign URLs, verify uploads, serve playback authorization, and delete expired evidence. |
| Desktop | S3-compatible object endpoint | Egress TCP 443 | Upload bytes directly through signed URLs. |
| Desktop | API ingress | Egress TCP 443 | API operations; evidence bytes also pass through this path only when API relay is explicitly selected. |
| Reviewer browser | S3-compatible object endpoint | Egress TCP 443 | Fetch media. Allow GET/HEAD, byte ranges, and the review app's CORS origin. |
| Desktop and reviewer browser | API ingress | Egress TCP 443 | API requests and durable change-feed WebSockets. |
| API | LiveKit control endpoint | Egress TCP 443 | Create and remove participants for live viewing. |
| Desktop and reviewer browser | LiveKit WSS and media endpoints | TCP 443 plus configured UDP/TCP media ports | WebRTC signaling and media. Media does not pass through the toolkit API. |
| Hydra consent service | Entitlement API Service | Private in-cluster HTTP(S) | Optional trusted entitlement preparation. Do not expose publicly. |
| Analysis worker | API internal analysis routes | Private in-cluster HTTPS | Optional queued analysis. The worker has no direct database or bucket access. |

The chart NetworkPolicy, when enabled, limits API ingress to the release
namespace and explicitly allowed namespaces. It leaves egress open. It does
not configure cloud firewalls or enable desktop access through the cluster.
Verify DNS, TLS, signed URL hostnames, CORS, and LiveKit media paths from the
real client networks.

If the recorder cannot reach object storage, operators can enable the API
upload relay with explicit concurrency, ingress-rate, and egress-rate limits.
The desktop must select `api_relay` and a configured relay URL; direct storage
remains the default and has no automatic fallback. Relay traffic uses the API
ingress and the API-to-object-store egress path. If the configured relay URL is
cross-origin from the desktop app, configure the ingress to allow that app's
origin and the `Authorization` and `Content-MD5` headers. See [Helm relay
settings](deploy-with-helm.md#optional-api-upload-relay).

## Health and metrics

Use `/healthz` for liveness and `/readyz` for PostgreSQL readiness. A ready API
does not prove OIDC, storage, or LiveKit connectivity. Verify those dependencies
with a staged end-to-end workflow.

Metrics are disabled by default. To enable them, add a random
`METRICS_BEARER_TOKEN` of at least 32 bytes to the API Secret and set
`metrics.enabled: true`. Keep `/metrics` internal and scrape with
`Authorization: Bearer <token>`. Do not publish it through public ingress. The
metrics cover HTTP route and latency counts, API overload, PostgreSQL pool
health, pending upload and validation age, change-feed delivery age, capture
coverage gaps, and live-view lease/reconciliation state. Lease counts are
database records, not proof of connected LiveKit participants.

Example authenticated scrape from an authorized workstation:

```sh
curl --fail-with-body --silent --show-error \
  --header "Authorization: Bearer $METRICS_BEARER_TOKEN" \
  https://proctoring.example.com/metrics
```

In production, scrape through the internal Service or configured ServiceMonitor
instead of exposing the metrics path on the public ingress.

## Upgrades and rollback

The Helm migration hook runs before API rollout using its separate DDL Secret.
Keep migrations additive while old and new replicas overlap, and verify that
compatibility in staging. `helm rollback` changes chart and workload state. It
does not reverse database migrations or object-store changes. Roll back only to
an application release compatible with the current schema:

```sh
helm history proctoring --namespace proctoring
helm rollback proctoring REVISION --namespace proctoring --wait --timeout 10m
kubectl -n proctoring rollout status deployment/proctoring --timeout=2m
```

WebSocket clients reconnect after rollout and resume from their durable
collection cursor. Do not rely on a connection surviving a pod restart.

## Backup and restore

Treat PostgreSQL, evidence objects, and the session credential pepper as one
recovery set. Store chart/image digests, runtime configuration, OIDC issuer and
audience, and backup timestamps with the recovery record. The pepper must be
restored unchanged for existing session credentials to continue working.

Before upgrades and on the organization's recovery schedule, take a
PostgreSQL custom-format backup with a backup role:

```sh
umask 077
BACKUP_FILE="proctoring-$(date -u +%Y%m%dT%H%M%SZ).dump"
pg_dump --format=custom --file="$BACKUP_FILE" "$BACKUP_DATABASE_URL"
sha256sum "$BACKUP_FILE" > "$BACKUP_FILE.sha256"
```

Use the object provider's supported backup or versioning process for the
evidence bucket. Retention cleanup removes object bytes while retaining session
metadata and integrity receipts. A database dump alone cannot restore media.
Bucket copies alone cannot restore manifests, audit records, and receipts.
Ensure backup retention does not conflict with the authoritative evidence
retention and deletion policy.

Restore into isolated infrastructure and a non-production bucket. Never
validate a restore against production:

```sh
sha256sum --check "$BACKUP_FILE.sha256"
createdb --maintenance-db "$RESTORE_ADMIN_DATABASE_URL" proctoring_restore_check
pg_restore --exit-on-error --no-owner --dbname "$RESTORE_DATABASE_URL" "$BACKUP_FILE"
DATABASE_URL="$RESTORE_DATABASE_URL" cargo test --locked -p proctoring-server \
  --test migration_acceptance -- --exact migrations_apply_and_preserve_operational_invariants
```

Recreate required roles and grants before restoring. Verify the restored API
can read metadata and receipts, then reconcile media objects against the
corresponding restored or recovered bucket. Record restore duration, source
release, backup time, and missing objects. This procedure does not by itself
qualify failover or establish a recovery-time objective.

### Retention and rollback rehearsal

When upgrading from v0.1.7, use a matching server and chart that include
migrations 0032 and 0033. Apply them in order. The first replaces a
constraint left by 0002 that prevented a verified or unfinished upload from
entering the deleted state. The second validates existing rows in a separate
transaction. If an earlier purge removed bytes but failed to commit metadata,
leave the session eligible for the next retention scan. Check the provider
for deletion, the session's `retained_deleted_at`, each object's
`retention_deleted_at`, absence of recovery windows and exactly one
`session.retention_purged` change. Investigate overdue sessions and failed
provider operations before declaring the purge complete.

On a disposable development host with Docker, a Rust toolchain, FFmpeg,
Tesseract and English data, run the isolated recovery fixture from the
repository root. The two PostgreSQL instances, both RustFS buckets and all
credentials are created for the test. The server and worker run locally.

```sh
cargo build --workspace --locked
PROCTORING_TEST_RUSTFS=1 python3 scripts/recovery_e2e.py
```

To exercise the schema 31 upgrade and runtime rollback, also set
`PROCTORING_PRIOR_BIN_DIR` to a directory containing the trusted v0.1.7
`proctoring-server` and `proctoring-analysis-worker` binaries. A prior
server admits the participant before the upgrade. The current server
resumes the upload. The prior worker processes a retry and the prior server
opens the restored database with `SKIP_MIGRATIONS=true`. Check that each
migration checksum matches, the same job finished on attempt two, and the
original task credential no longer works. The restored manifest, media
hashes, OCR result and change cursor must match the originals. Keep migrations
under the current release's migration job during this rollback. This test
does not establish compatibility with arbitrary earlier releases.

## PostgreSQL acceptance checks

Use disposable empty databases. Tests silently skip their database assertions
when their URL variables are absent: the server tests use `DATABASE_URL`, and
the entitlement service uses `PLATFORM_ENTITLEMENTS_TEST_DATABASE_URL`.

```sh
export DATABASE_URL=postgresql://postgres:postgres@127.0.0.1:5432/proctoring_test
export PLATFORM_ENTITLEMENTS_TEST_DATABASE_URL=postgresql://postgres:postgres@127.0.0.1:5432/platform_entitlements_test
cargo test --locked -p proctoring-server --test migration_acceptance -- --exact migrations_apply_and_preserve_operational_invariants
cargo test --locked -p proctoring-server expired_retention_dead_letters_jobs_and_revokes_task_credentials
cargo test --locked --manifest-path services/platform-entitlements/Cargo.toml
```

These tests apply embedded migrations and insert fixtures. Run them only against
disposable databases. Confirm the CI database jobs remain required for changes
to migrations and service behavior.

## Upgrade OCR event storage

Deploy the API migration and the updated ingestion and read paths before
updating recorders. Older recorders may still send recognized words. Keep
request body capture disabled at proxies and in application tracing. Upgrade
the recorders before admitting any participant whose policy prohibits sending
text. New clients suppress recognized text before writing their event queue.

On a restricted database connection, run the read-only
`scripts/ocr-inventory.sql` with a statement timeout appropriate to the
database. It counts OCR rows and suspicious payload shapes in each table.
A session can have copies in all three tables. The counts cannot establish
whether a particular string contains personal data.

If the count of unrecognized rows is positive, restrict exports and notify
the data owner. Inventory downstream projections, log sinks, backups and
replicas separately. With the owner's approval, rehearse replacement on a
restricted restored copy using the same OCR projection as ingestion. Preserve
event identity, order, timestamps, audit cursors and acknowledgements. Check
replay and conflicts before applying an approved remediation to live data.
Repeat the count after remediation and verify restoration procedures cannot
reintroduce old exports. Do not print event bodies in a report.

The upgrade filters historical audit and change responses and rewrites
queued and acknowledged OCR payloads when the desktop journal opens.
Historical server rows, SQLite free pages, WAL files and backups can retain
prior bytes. The upgrade makes no guarantee of physical erasure.
