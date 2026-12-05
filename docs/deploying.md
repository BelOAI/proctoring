# Deploying Proctoring Toolkit

## Kubernetes quickstart

This path installs the API as the `proctoring` Helm release, configures a
test desktop client, and verifies one submitted recording. The chart runs
the API and its migration Job. The analysis worker and Hydra entitlement
service are optional.

### Prepare dependencies

| Dependency | What to provide |
| --- | --- |
| Kubernetes, Helm 3, and `kubectl` | A cluster context with access to install a namespaced release and an HTTPS ingress controller. Point your API DNS name at the ingress and provision a trusted certificate in the release namespace. |
| PostgreSQL | A dedicated database reachable from the cluster, with separate migration and runtime logins. |
| S3-compatible storage | A private bucket and credentials scoped to its object operations, including upload, multipart, read, and deletion. Use an HTTPS endpoint reachable from the API pod, participant desktop, and reviewer browser. Those clients use URLs signed for that hostname. |
| OIDC and JWKS | An issuer with discovery, Authorization Code with PKCE, and RSA-signed JWT access tokens. The desktop must reach discovery, authorization, and token endpoints. The API must reach the JWKS URL. Configure the entitlement claim before testing sign-in. [OIDC claim reference](oidc-claims.md) |
| LiveKit | An endpoint, API key, and API secret of at least 32 bytes. The server requires the settings at startup. For live sessions, the API must reach the control endpoint and desktops and reviewers must reach the WSS endpoint and configured media ports. [Live viewing](live-view-leases.md) |

Use the same issuer string and audience the provider puts in `iss` and
`aud`. Supported signing algorithms are RS256, RS384, and RS512. The
example uses RS256 and the default `ext.proctoring` claim path. Replace the
JWKS URL with the provider's actual `jwks_uri`.

### Create the database roles

On a fresh PostgreSQL database, run the following in `psql` as a database
administrator. Use unique passwords when prompted. If your provider manages
logins, use its equivalent role setup and run the grants against the new
toolkit database.

```sql
CREATE ROLE proctoring_migrator LOGIN;
CREATE ROLE proctoring_runtime LOGIN;
\password proctoring_migrator
\password proctoring_runtime
CREATE DATABASE proctoring;
REVOKE CONNECT ON DATABASE proctoring FROM PUBLIC;
GRANT CONNECT ON DATABASE proctoring TO proctoring_migrator, proctoring_runtime;
\connect proctoring
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT USAGE, CREATE ON SCHEMA public TO proctoring_migrator;
GRANT USAGE ON SCHEMA public TO proctoring_runtime;
ALTER DEFAULT PRIVILEGES FOR ROLE proctoring_migrator IN SCHEMA public
  GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO proctoring_runtime;
ALTER DEFAULT PRIVILEGES FOR ROLE proctoring_migrator IN SCHEMA public
  GRANT USAGE, SELECT ON SEQUENCES TO proctoring_runtime;
```

The Helm hook applies SQLx migrations with the migration Secret before the
API starts. The API runs with `SKIP_MIGRATIONS=true` and the runtime Secret. Keep these
roles separate for future upgrades.

### Create the Kubernetes Secrets and values

Run the shell commands from the repository root using a Bash-compatible shell.
Check `kubectl config current-context`, then create the namespace on first
install.

```sh
kubectl create namespace proctoring
cp docs/examples/helm-values.yaml proctoring-values.yaml
```

Set the issuer, audience, JWKS URL, ingress class, DNS name, and TLS Secret
in [the values example](examples/helm-values.yaml) you copied. Provision
`proctoring-ingress-tls` there through your certificate controller or create
it with `kubectl -n proctoring create secret tls proctoring-ingress-tls
--cert=/path/to/fullchain.pem --key=/path/to/privkey.pem`.

Fill in the following two `KEY=value` files outside the checkout in a private
directory with file permissions `0600`. Generate the stable session pepper
and the analysis-worker shared secret with `openssl rand -hex 32`. Keep the
pepper stable across upgrades. `ANALYSIS_WORKER_SECRET` is required by the API
even when the optional worker is disabled; reuse its value in the worker Secret
if you enable that component.

```sh
SESSION_CREDENTIAL_PEPPER=$(openssl rand -hex 32)
ANALYSIS_WORKER_SECRET=$(openssl rand -hex 32)
```

Copy each value into the matching key in `server.env`; store the pepper in your
recovery system as well as the Kubernetes Secret.

Runtime file `server.env`

```dotenv
DATABASE_URL=postgresql://proctoring_runtime:URL_ENCODED_PASSWORD@db.example.com:5432/proctoring?sslmode=verify-full
SESSION_CREDENTIAL_PEPPER=REPLACE_WITH_GENERATED_PEPPER
ANALYSIS_WORKER_SECRET=REPLACE_WITH_GENERATED_SECRET
S3_ENDPOINT=https://objects.example.com
S3_REGION=us-east-1
S3_ACCESS_KEY_ID=REPLACE_WITH_BUCKET_KEY_ID
S3_SECRET_ACCESS_KEY=REPLACE_WITH_BUCKET_SECRET
S3_BUCKET=proctoring-evidence
LIVEKIT_URL=wss://live.example.com
LIVEKIT_API_KEY=REPLACE_WITH_LIVEKIT_KEY
LIVEKIT_API_SECRET=REPLACE_WITH_LIVEKIT_SECRET
```

Migration file `migration.env`

```dotenv
DATABASE_URL=postgresql://proctoring_migrator:URL_ENCODED_PASSWORD@db.example.com:5432/proctoring?sslmode=verify-full
```

Use your provider's PostgreSQL TLS and CA settings and object-store region
(`auto` for Cloudflare R2). The API uses path-style S3 URLs. For a
cross-origin reviewer app, configure the bucket for that origin and allow
media GET/HEAD and byte-range requests as needed by your browser player.
Capture uploads go from the native app to storage. Keep credentials out of
chart values and the checkout.

```sh
kubectl -n proctoring create secret generic proctoring-server-secrets \
  --from-env-file=/path/to/private/server.env
kubectl -n proctoring create secret generic proctoring-migration-secrets \
  --from-env-file=/path/to/private/migration.env
```

### Install the versioned release

Use a server chart version listed in the [release evidence](releasing.md#server-and-helm-releases).
The published chart already pins the API image by digest. If GHCR denies an
anonymous chart pull, sign in with credentials authorized to read the chart.
For private images, also provision an image pull Secret for the Kubernetes
nodes and include it in the values. If you lack package access, use the
[source build](#build-and-deploy-from-source).

```sh
helm registry login ghcr.io --username "$GHCR_USER"
```

For example, if a cluster secret manager has created `ghcr-pull` as a
`kubernetes.io/dockerconfigjson` Secret for GHCR in the `proctoring`
namespace, add the following to `proctoring-values.yaml`. For manual
provisioning, import a Docker config that contains the registry credentials
under `auths` using
`kubectl -n proctoring create secret generic ghcr-pull --type=kubernetes.io/dockerconfigjson --from-file=.dockerconfigjson=/path/to/private/registry-config.json`.
Use a read-only pull credential and a config with inline auth for that registry.

```yaml
imagePullSecrets:
  - name: ghcr-pull
```

```sh
CHART_VERSION=0.1.4
helm upgrade --install proctoring oci://ghcr.io/beloai/charts/proctoring \
  --version "$CHART_VERSION" --namespace proctoring \
  --values proctoring-values.yaml --wait --timeout 10m
kubectl -n proctoring rollout status deployment/proctoring --timeout=2m
API_ORIGIN=https://proctoring.example.com
curl --fail-with-body --silent --show-error "$API_ORIGIN/healthz"
curl --fail-with-body --silent --show-error "$API_ORIGIN/readyz"
```

The `server-release-0.1.4` artifact includes the chart archive, its
checksums, and the exact image and source references. Verify its manifest and
checksums before using the packaged chart; keep the artifact with the
deployment record.

The health endpoint checks whether the process accepts requests. Readiness
checks PostgreSQL connectivity. Verify OIDC and object storage with the recording
test below. Test LiveKit separately if your workflows use live viewing.

### Build and deploy from source

Use this path when you cannot pull the published artifacts or you are
evaluating a newer source revision. Check out a pinned commit. Build from the
repository root using Docker Buildx and a registry that your cluster can
reach. Sign in to that registry with push access before building. Choose
`linux/amd64` or `linux/arm64` to match your nodes. For mixed clusters, use a
builder that supports both platforms and pass them as a comma-separated list.

```sh
SOURCE_SHA=$(git rev-parse HEAD)
IMAGE_REPOSITORY=registry.example.com/proctoring/server
TARGET_PLATFORM=linux/amd64
BUILD_METADATA=$(mktemp)
docker buildx build --platform "$TARGET_PLATFORM" \
  --file services/server/Dockerfile --tag "$IMAGE_REPOSITORY:$SOURCE_SHA" \
  --metadata-file "$BUILD_METADATA" --push .
IMAGE_DIGEST=$(jq -er '."containerimage.digest"' "$BUILD_METADATA")
helm upgrade --install proctoring ./deploy/chart --namespace proctoring \
  --values proctoring-values.yaml \
  --set-string image.repository="$IMAGE_REPOSITORY" \
  --set-string image.digest="$IMAGE_DIGEST" --set image.requireDigest=true \
  --wait --timeout 10m
rm -- "$BUILD_METADATA"
```

Use the same source revision for the configured desktop build. For a
published chart, find the chart build's source commit in its release
manifest. The desktop demo and the server chart can have independent release
versions.

### Verify a recording

1. Configure the identity provider with one eligible test participant, one
   reviewer scoped to the test collection, and a collection-scoped service
   token for the change feed. Use the [assessment example](platform-integration.md)
   to issue their claims. Start with recording and evidence scopes only.
2. [Build and connect the desktop](../desktop/README.md#connect-to-your-deployment).
   Sign in as the participant, permit screen capture, make a short recording
   of synthetic material, stop it, and select **Submit session**. Wait for
   submission to finish and confirm the expected bytes have been uploaded.
3. Read `GET /v1/changes?collection_id=<collection-uuid>&after=0` with
   the service token. Find the session ID in `session.admitted` and verify
   that `session.storage_completed` reports the submitted manifest. For an
   SDK-managed session, the admitted credential also authorizes
   `GET /v1/sessions/{session_id}` to query storage and validation state.
4. Read `GET /v1/sessions/{session_id}/playback` with the reviewer token.
   After validation, open the returned signed URL from a valid object in
   [React review](../sdks/react-review/README.md). Verify playback against
   the recorded sample. Use a fresh token assigned to a different collection
   against the same session and expect HTTP 403.

For the API checks, set `COLLECTION_ID` to your test collection UUID and
load the test credentials into `PROJECTION_TOKEN` and `REVIEWER_TOKEN` from
your identity provider. Read the `session_id` from the admission event into
`SESSION_ID`. This prints receipt metadata and media validation without
printing signed media URLs.

```sh
curl --fail-with-body --silent --show-error --get \
  --header "Authorization: Bearer $PROJECTION_TOKEN" \
  --data-urlencode "collection_id=$COLLECTION_ID" --data-urlencode "after=0" \
  "$API_ORIGIN/v1/changes" |
  jq '.items[] | select(.event_type == "session.admitted" or .event_type == "session.storage_completed") | {event_type, session_id, manifest_id: .payload.manifest_id, object_count: .payload.object_count}'

curl --fail-with-body --silent --show-error \
  --header "Authorization: Bearer $REVIEWER_TOKEN" \
  "$API_ORIGIN/v1/sessions/$SESSION_ID/playback" |
  jq '.items[] | {object_id, media_validation_status, playable: (.url != null)}'
```

### Troubleshooting

| Symptom | Check |
| --- | --- |
| Helm times out during migration | Inspect `kubectl -n proctoring get jobs,pods` and `kubectl -n proctoring logs job/proctoring-migrate` while the failed Job is present. Check PostgreSQL reachability, TLS, and the migration role's permissions. Successful hook Jobs are deleted. |
| Chart pull returns 401 or pods show `ImagePullBackOff` | Authenticate the Helm client for OCI chart access. For pods, inspect `kubectl -n proctoring describe pod <pod>` and check that the referenced pull Secret is in the release namespace and can read the pinned image. |
| Ingress or TLS fails | Check the ingress class, DNS, certificate hostname and chain, and paths. `kubectl -n proctoring port-forward svc/proctoring 8080:8080` lets you check the API at `http://127.0.0.1:8080/healthz` separately. |
| Browser sign-in returns to the app but admission fails | Check discovery and JWKS reachability, `iss`, `aud`, the key ID and signature algorithm, and the entitlement in the signed access token. HTTP 401 indicates a token validation problem. HTTP 403 indicates a grant or policy problem. |
| Recording completes but uploads stay pending | Inspect the desktop's upload status and verify that the signed S3 endpoint is reachable from the participant network. Check bucket permissions, region, clock skew, and the configured upload deadline. |
| Reviewer sees no playable objects | Check that the session is submitted and media validation has finished, the reviewer is assigned to the session or collection, and the signed URL has not expired. Check object-store DNS, TLS, browser media access and CORS, and API logs for ffprobe or scratch-space errors. |

## Deployment reference

For ongoing service ownership, network requirements, database acceptance
checks, and backup/restore procedures, see [Operations](operations.md).

Review the [chart defaults](../deploy/chart/values.yaml) before tuning the
release.

The chart runs the API as UID/GID 10001 with the RuntimeDefault seccomp
profile, a read-only root filesystem, and dropped Linux capabilities. Media
validation uses the `emptyDir` at `mediaValidation.tmpdir`. The chart
defaults to 20 GiB of scratch and a 21 GiB per-pod ephemeral-storage limit.
Size node ephemeral disk and validation concurrency for your workload.

Keep each environment's database, session pepper, bucket, and LiveKit
credentials separate. The retention worker deletes object keys on schedule
and records purge receipts. Match bucket lifecycle policy to your retention
requirements and verify versioned-object deletion on your selected provider.
Keep the database and session pepper together in your recovery plan so
existing credentials remain usable after restore.

### Analysis worker

The worker is disabled by default. Enable it with
`analysisWorker.enabled=true` after creating its dedicated Secret. Put the
same `ANALYSIS_WORKER_SECRET` (at least 32 bytes) in the API and worker Secrets.
Set `PROCTORING_API_BASE` in the worker Secret to the trusted HTTPS origin
of the server, without a `/v1` suffix. It may include approved model configuration. Keep database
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

### Optional Hydra entitlement API

The Platform entitlement API is disabled by default because it reads a
trusted host-owned eligibility projection and accepts a Hydra-only service
credential. To enable it, set `platformEntitlements.enabled=true` and provide
`platformEntitlements.existingSecret` with the runtime projection
`DATABASE_URL` and `HYDRA_CONSENT_SERVICE_TOKEN`. Configure
`platformEntitlements.migrations.existingSecret` separately with a DDL-capable
`DATABASE_URL` for its pre-install/pre-upgrade migration Job. Keep this API
private to Hydra and the trusted projection writer. The chart does not create
or populate eligibility records.

### Ingress and network policy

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
object-storage, and LiveKit endpoints. The [network paths runbook](operations.md#network-paths)
lists the client, provider, and optional component flows to allow in your
cluster and external firewalls.

### Upgrade and rollback

The chart uses a rolling update with `maxSurge: 1`, `maxUnavailable: 0`, five
seconds of minimum ready time, and a 45-second pod termination grace period.
The server handles SIGTERM and Ctrl-C through Axum graceful shutdown so the
pod stops accepting new connections and drains active HTTP requests before the
container exits. WebSocket clients should reconnect and continue from their
durable cursor; do not rely on a connection surviving a rollout.

Database migrations run in a dedicated Helm hook Job before API rollout. Keep
migrations additive while old and new replicas overlap, and verify that
compatibility window in staging before rollout. Helm rollback changes the
workload/chart; it does not undo PostgreSQL migrations or object-store changes.
Follow [Backup and restore](operations.md#backup-and-restore) before each
release and verify recovery in an isolated environment. If a rollout fails,
inspect the current release and migration state, then roll back only to an
application version compatible with the schema already applied:

```sh
helm history proctoring --namespace proctoring
helm rollback proctoring "$REVISION" --namespace proctoring --wait --timeout 10m
```

The [Helm KinD smoke workflow](../.github/workflows/chart-k8s-smoke.yml)
exercises install, upgrade, and rollback on disposable infrastructure.
Exercise rolling schema compatibility and dependency behavior in staging with
your own data and infrastructure.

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

### Metrics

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
queue age must be observed on the desktop. The outbox has no global
consumer acknowledgment, so page delivery age is not a projection backlog
metric. Pool probe latency is not a per-query pool-wait histogram. Use database
and host-projection telemetry to qualify those separate concerns.
