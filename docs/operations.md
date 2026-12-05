# Operating Proctoring Toolkit

This runbook covers operator checks for a deployed API and its data services.
The quickstart and pinned Helm installation are in [Deploying](deploying.md).

## Network paths

Allow only the paths required by the enabled workflows. Ports shown are the
usual HTTPS/WSS and PostgreSQL ports; use the actual ports configured by your
providers.

| Source | Destination | Direction | Purpose |
| --- | --- | --- | --- |
| Participant desktop | OIDC discovery, authorization, and token endpoints | Egress TCP 443 | Sign in with Authorization Code and PKCE. |
| API pods | OIDC JWKS URL | Egress TCP 443 | Validate host-issued access tokens. |
| API pods and migration Job | PostgreSQL | Egress TCP 5432 or provider port | API persistence and schema migrations. Restrict migration credentials to the Job. |
| API pods | S3-compatible object endpoint | Egress TCP 443 | Sign upload/playback URLs, confirm and delete evidence. |
| Participant desktop | S3-compatible object endpoint | Egress TCP 443 | Upload evidence directly using signed URLs. |
| Reviewer browser | S3-compatible object endpoint | Egress TCP 443 | Fetch playback media using signed URLs; allow GET/HEAD, byte ranges, and the review app's CORS origin. |
| Participant desktop and reviewer browser | API ingress | Egress TCP 443 | API calls, durable changes, and WebSocket change feed. |
| API pods | LiveKit API/control endpoint | Egress TCP 443 | Create and remove LiveKit participants when live viewing is enabled. |
| Participant desktop and reviewer browser | LiveKit WSS endpoint | Egress TCP 443 | Signaling for live viewing. |
| Participant desktop and reviewer browser | LiveKit media ports | Egress UDP/TCP as configured by LiveKit | WebRTC media. Configure the LiveKit firewall and TURN relay policy for the deployment; media does not traverse the toolkit API. |
| Hydra consent service | Platform entitlement API | In-cluster/private HTTP(S) | Optional entitlement preparation. Keep this path private and allow only the trusted caller. |
| Analysis worker pods | API internal analysis endpoints | In-cluster HTTPS | Optional queued analysis. Workers do not connect directly to PostgreSQL or object storage. |

The chart's optional NetworkPolicy controls ingress to the API and leaves
egress open by default. Enabling it does not create cloud firewall rules or
allow external desktop traffic through the cluster. Apply provider-specific
egress and ingress rules separately and verify DNS, TLS, signed URL hostnames,
and LiveKit media connectivity from the actual client networks.

## Database acceptance checks

Run PostgreSQL-backed acceptance checks against disposable databases. The
server migration acceptance test and analysis retention test skip when
`DATABASE_URL` is absent. The entitlement service uses the separate
`PLATFORM_ENTITLEMENTS_TEST_DATABASE_URL`; it also skips when that value is
absent. Do not treat an unconfigured local `cargo test` run as evidence that
these database checks passed.

For example, create an isolated PostgreSQL instance and two empty databases,
then set the variables before running the test suites:

```sh
export DATABASE_URL=postgresql://postgres:postgres@127.0.0.1:5432/proctoring_test
export PLATFORM_ENTITLEMENTS_TEST_DATABASE_URL=postgresql://postgres:postgres@127.0.0.1:5432/platform_entitlements_test
cargo test --locked -p proctoring-server --test migration_acceptance -- --exact migrations_apply_and_preserve_operational_invariants
cargo test --locked -p proctoring-server expired_retention_dead_letters_jobs_and_revokes_task_credentials
cargo test --locked --manifest-path services/platform-entitlements/Cargo.toml
```

Use fresh databases or a disposable PostgreSQL container: these tests apply
embedded migrations and insert test rows. Confirm the CI PostgreSQL jobs remain
required checks for changes to migrations and service behavior.

## Backup and restore

Back up PostgreSQL and object storage as a coordinated recovery set. Preserve
the `SESSION_CREDENTIAL_PEPPER` separately in the same access-controlled
recovery system; existing admitted credentials cannot be checked after restore
if the pepper is lost or changed. Preserve the deployed chart/image digests,
configuration, OIDC settings, and release manifest with the backup record.

Before a release and on the organization's recovery schedule, take a
consistent PostgreSQL backup using a database owner or backup role:

```sh
umask 077
pg_dump --format=custom --file=proctoring-$(date -u +%Y%m%dT%H%M%SZ).dump "$BACKUP_DATABASE_URL"
sha256sum proctoring-*.dump > SHA256SUMS
```

Use your object store's supported versioning or backup mechanism for the
evidence bucket. Retention cleanup deletes evidence objects while keeping
metadata and integrity receipts; ensure your object-store recovery policy is
consistent with the authoritative retention and deletion requirements. A
database snapshot alone does not contain the evidence bytes, and copying bucket
objects alone does not preserve session manifests, audit records, and receipts.

Restore into an isolated database and a non-production bucket or namespace.
Never point a validation restore at production. Create the target database with
the expected roles/grants, verify the dump digest, restore, and run the
migration acceptance test against the restored database:

```sh
sha256sum --check --strict SHA256SUMS
createdb --maintenance-db "$RESTORE_ADMIN_DATABASE_URL" proctoring_restore_check
pg_restore --exit-on-error --no-owner --dbname "$RESTORE_DATABASE_URL" proctoring-<timestamp>.dump
DATABASE_URL="$RESTORE_DATABASE_URL" cargo test --locked -p proctoring-server --test migration_acceptance -- --exact migrations_apply_and_preserve_operational_invariants
```

Verify that the restored API can read session metadata and integrity receipts,
and verify object availability only against the corresponding restored or
reconciled bucket. Record restore duration, backup timestamp, source release,
and any missing objects. Keep schema rollback expectations explicit: Helm
rollback does not reverse applied database migrations or object-store changes.
