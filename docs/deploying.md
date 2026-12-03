# Deploying the proctoring services

The Helm chart deploys the API and can enable the analysis worker and the
Platform entitlement API. It does not install PostgreSQL, S3-compatible
storage (including the bucket), OIDC/JWKS, LiveKit, or LiveKit's shared Redis.
Keep each environment's database, object namespace, and credentials isolated.
The API issues short LiveKit grants from durable viewing leases and runs a
lease reaper; it does not deploy the LiveKit media servers.

## Required configuration

Set the public OIDC configuration and reference a Kubernetes Secret using
`deploy/chart/values.yaml`:

| Secret key | Purpose |
| --- | --- |
| `DATABASE_URL` | PostgreSQL connection string |
| `SESSION_CREDENTIAL_PEPPER` | Random secret of at least 32 bytes used to hash admitted session credentials |
| `S3_ENDPOINT` | S3-compatible endpoint, including scheme |
| `S3_REGION` | Provider region (`auto` for Cloudflare R2) |
| `S3_ACCESS_KEY_ID` | Scoped object-store key ID |
| `S3_SECRET_ACCESS_KEY` | Scoped object-store secret |
| `S3_BUCKET` | Environment-specific bucket |
| `LIVEKIT_URL` | WebSocket endpoint for participant clients or HTTP endpoint for the control API |
| `LIVEKIT_API_KEY` | LiveKit API key |
| `LIVEKIT_API_SECRET` | LiveKit API secret |
| `METRICS_BEARER_TOKEN` | At least 32 random bytes; required when `metrics.enabled=true` |
| `ANALYSIS_WORKER_SECRET` | At least 32 random bytes shared only by the API and analysis worker |

The API secret also contains `DATABASE_URL` for a runtime database role
without DDL privileges. Configure `migrations.existingSecret` separately
with a `DATABASE_URL` whose role can apply SQLx migrations. The chart runs
the `proctoring-server migrate` command as a Helm pre-install/pre-upgrade Job,
then starts API replicas with `SKIP_MIGRATIONS=true`. Do not reuse the
migration credential in the API Deployment.

The chart injects the API secret as environment variables and passes issuer,
audience, JWKS URL, entitlement claim path (`ext.proctoring` by default),
allowed signing algorithms (RS256 by default) and HTTP port as configuration.
The first implementation accepts RSA `RS256`, `RS384`, and
`RS512`; unsupported values fail startup. Never put credentials in
Helm values or a checked-in environment file. Give the server access only to
the required bucket and configure object lifecycle/retention at the provider to
match the authoritative session retention policy. The worker deletes object
keys and records purge receipts; provider versioning/lifecycle behavior still
needs qualification against the chosen bucket configuration.

The chart runs as UID/GID 10001 with the RuntimeDefault seccomp profile,
read-only root filesystem, no privilege escalation, and all Linux capabilities
dropped. Media validation writes private scratch files to its mounted `emptyDir`
at `mediaValidation.tmpdir`; its default 20 GiB size limit accommodates the
worker's maximum of four concurrent 5 GiB objects. The pod has a 21 GiB
ephemeral-storage limit. Size the node's ephemeral disk and worker count for
your deployment; otherwise validation reports unavailable/retry outcomes when
scratch space is exhausted.

## Analysis worker

The worker is disabled by default. Enable it with
`analysisWorker.enabled=true` after creating its dedicated Secret. The worker
Secret contains the shared `ANALYSIS_WORKER_SECRET` and
`PROCTORING_API_BASE` set to the trusted HTTPS origin of the server, without
a `/v1` suffix. It may include approved model configuration. Keep database
credentials in the separate server and migration secrets. The API creates durable
analysis work when a session is completed. Worker replicas claim tasks from
the API's internal queue and receive credentials restricted to one session,
collection, operation set, and retention deadline. No host trigger or message
broker is required.

Each worker replica has a dedicated persistent volume for its SQLite WAL state
and queued result payloads. Set `analysisWorker.state.size` and, when needed,
`analysisWorker.state.storageClassName` for the cluster. Do not point
multiple replicas at one shared SQLite volume. Configure model files through a
read-only existing PVC using `analysisWorker.models.existingClaim`; verify the
configured model IDs and SHA-256 digests against the approved model manifest.
The chart does not download, bundle, or implicitly approve model artifacts.
Keep `analysisWorker.enabled=false` until the model and inference runtime are
available to the selected deployment.

## Platform entitlement API

The Platform entitlement API is disabled by default because it reads a
trusted host-owned eligibility projection and accepts a Hydra-only service
credential. To enable it, set `platformEntitlements.enabled=true` and provide
`platformEntitlements.existingSecret` with the runtime projection
`DATABASE_URL` and `HYDRA_CONSENT_SERVICE_TOKEN`. Configure
`platformEntitlements.migrations.existingSecret` separately with a DDL-capable
`DATABASE_URL` for its pre-install/pre-upgrade migration Job. Keep this API
private to Hydra and the trusted projection writer. The chart does not create
or populate eligibility records.

## Ingress and monitoring

The API Service is `ClusterIP` by default. Enable `ingress.enabled` and
configure `ingress.hosts`, TLS, and controller annotations only when the
cluster's ingress controller terminates TLS. Metrics stay on the internal
Service; `metrics.serviceMonitor.enabled=true` requires both
`metrics.enabled=true` and the Prometheus Operator CRD. The ServiceMonitor
references the bearer-token Secret and key configured under
`metrics.serviceMonitor`.

`networkPolicy.enabled=true` restricts API ingress to pods in the release
namespace and explicitly listed `networkPolicy.ingressNamespaces`. Egress
stays open so the API can reach its configured PostgreSQL, OIDC,
object-storage, and LiveKit endpoints; apply provider-specific egress policy
in the cluster layer.

## Rolling deployment and rollback

The chart uses a rolling update with `maxSurge: 1`, `maxUnavailable: 0`, five
seconds of minimum ready time, and a 45-second pod termination grace period.
The server handles SIGTERM and Ctrl-C through Axum graceful shutdown so the
pod stops accepting new connections and drains active HTTP requests before the
container exits. WebSocket clients should reconnect and continue from their
durable cursor; do not rely on a connection surviving a rollout.

Deploy a pinned release and wait for readiness explicitly:

```sh
helm upgrade --install proctoring oci://ghcr.io/beloai/charts/proctoring \
  --version "$CHART_VERSION" \
  --namespace proctoring --create-namespace \
  -f environment-values.yaml \
  --wait --timeout 10m
```

Published chart packages are staged with `image.requireDigest: true`. Helm
rendering fails if a deployment values file clears the pinned SHA-256 image
digest, so an environment override cannot silently fall back to a mutable tag.
The source chart keeps `requireDigest: false` for local rendering and
development installs; production deployments should use the published OCI
package.

Database migrations run in a dedicated Helm hook Job before API rollout. Keep migrations additive while
old and new replicas overlap, and verify that compatibility window in staging
before rollout. Helm rollback changes the workload/chart; it does not undo
PostgreSQL migrations or object-store changes. Before each release, retain a
PostgreSQL backup and verify restore into an isolated database. If a rollout
fails, inspect the current release and migration state, then roll back only to
an application version compatible with the schema already applied:

```sh
helm history proctoring --namespace proctoring
helm rollback proctoring "$REVISION" --namespace proctoring --wait --timeout 10m
```

The CI chart check asserts the rolling-update and termination defaults render
as expected. It does not exercise a live Kubernetes rollout, migration
compatibility, backup restoration, or rollback; those remain staging
qualification gates.

The chart defaults to 512 active API requests per pod and 20 PostgreSQL
connections per pod. Requests unable to acquire an API slot within 100 ms
receive a retryable 429; database pool acquisition times out after two seconds.
Tune `server.apiMaxInFlight` and `server.databaseMaxConnections` together
against the database-wide connection budget and replica count. These values
bound overload; they do not establish capacity qualification.

WebSocket change notifications are capped at 64 connections per pod by
`server.changeWsMaxConnections`. Scale this against the projection consumer
count and PostgreSQL pool budget. Consumers must persist their own collection
cursor and continue polling `/v1/changes`; WebSocket pages only accelerate
delivery and cannot replace cursor recovery.

## Metrics

Prometheus text metrics are served at `/metrics`. The endpoint is disabled by
default (`metrics.enabled: false`). To enable it, set `metrics.enabled: true`
and add `METRICS_BEARER_TOKEN` to the existing Kubernetes Secret. Requests must
send `Authorization: Bearer <token>`; the server refuses to start if the token
is absent or shorter than 32 bytes. The chart Service is ClusterIP; keep scrape
traffic inside the cluster and do not publish this endpoint through public
Ingress.

The exporter reports HTTP count/latency using matched route templates (never
session IDs), API semaphore acquisition latency and overload count, SQLx pool
size/idle counts and a periodic two-second connection acquisition probe,
change-feed page delivery age, successful evidence-completion calls, newly
accepted capture gap/unavailable events, oldest server-registered uploads not
yet confirmed in storage, oldest stored objects awaiting media validation, and
LiveKit publisher lease grants.
Lease-grant latency is measured after host entitlement validation and excludes
LiveKit connection and first-frame delivery; use the live-view qualifier for
those client-observed stages.
It also samples effective viewer/publisher leases for available recording
sessions and LiveKit participants awaiting removal reconciliation. Publisher
leases count as active only while an unexpired viewer lease exists. These are
database lease counts, not connected-room counts; the sample-health gauge turns
unhealthy after a query failure or when no successful sample has arrived for 45
seconds. The sample-age gauge reports `-1` until the first successful query.
Capture coverage counters use only fixed `gap` and `unavailable` labels and
reset when a process restarts. Pool probe health is sampled every 15 seconds.
Upload and validation queue-age gauges use `-1` when their queue is empty or has
not yet been sampled. Their shared health gauge turns unhealthy after a query
failure or when no successful sample has arrived for 45 seconds. These server
ages do not measure the participant desktop's local SQLite upload queue; that
queue age must be observed by the branded client host. The outbox has no global
consumer acknowledgment, so page delivery age is not a projection backlog
metric. Pool probe latency is not a per-query pool-wait histogram. Use database
and host-projection telemetry to qualify those separate concerns.

## Rollout

Pin a chart version and image digest from the same toolkit compatibility
release. Review chart values and database migration behavior before rolling out.
Provide backups and restore verification for PostgreSQL before enabling
admission. Run migrations in a staging deployment and verify that old and new
replicas can coexist for the supported rolling-upgrade window.

`/healthz` reports process/API availability and remains independent of
dependency outages so Kubernetes does not restart a healthy process in a
database incident. `/readyz` performs a bounded PostgreSQL `SELECT 1` and is
used by the chart readiness probe; it deliberately does not probe OIDC, object
storage, or LiveKit because admitted-session work must tolerate OIDC outages
and these external systems have independent failure handling. Confirm object
storage and LiveKit behavior through operational telemetry and a controlled
staging session. The chart is not a production readiness signal by itself.

