# Deploy the server with Helm

Use this task to install the Proctoring API into a Kubernetes namespace with
PostgreSQL, object storage, OIDC, and LiveKit configured. The commands pin the
published evaluation chart to `0.1.7`. The chart pins the API, analysis
worker and entitlement service images by digest. Use the same release for
all three services. Check the [release manifest](../reference/downloads.md)
before changing the version.

The published chart includes the optional upload relay. It leaves the relay
disabled until you configure throughput limits. Managed Linux machine
authentication requires a newer matching server and chart. The published
`0.1.7` package predates that feature and the retention fixes in migrations
0032 and 0033.

## Before you start

You need Helm 3, `kubectl`, an HTTPS ingress controller and certificate, a
PostgreSQL database, a private S3-compatible bucket, an OIDC issuer, and a
LiveKit deployment. Confirm the active cluster before creating resources:

```sh
kubectl config current-context
```

The desktop and reviewer browser connect directly to signed object URLs. Use an
HTTPS object endpoint reachable from both clients and the API. Configure the
bucket CORS policy for the reviewer origin, and allow `GET`, `HEAD`, and byte ranges. The API requires LiveKit settings at startup even when a workflow does
not use live viewing. `LIVEKIT_API_SECRET` must be at least 32 bytes.

### Optional API upload relay

Keep direct object-store uploads as the default. Enable the relay only when a
recorder cannot reach object storage but can reach the API and the API can
reach storage. The relay transfers each request through API ingress and API
egress, so it is disabled unless all hard limits are configured. The chart
rejects enabled relay values without positive ingress and egress byte-per-second
ceilings, a concurrency limit from 1 to 8, and enough database connections for
`2 × maxConcurrent + 2`.

Set deployment values only after agreeing on those network budgets:

```yaml
server:
  databaseMaxConnections: 20
  uploadRelay:
    enabled: true
    maxConcurrent: 2
    ingressBytesPerSecond: 1048576
    egressBytesPerSecond: 1048576
```

The API enforces concurrency and both byte-rate ceilings across replicas using
the shared PostgreSQL database. It limits each relayed body to one 8 MiB object
or multipart part. The recorder must opt in separately by setting
`PROCTORING_UPLOAD_TRANSPORT=api_relay` and
`PROCTORING_UPLOAD_RELAY_BASE=https://upload.example.com/v1`; the relay URL can
use a dedicated ingress host with its own network policy. When that host is
cross-origin from the desktop app, configure ingress CORS for the app origin
and the `Authorization` and `Content-MD5` headers. There is no automatic
fallback. If the relay is disabled or its limits are saturated, upload fails
and the local recorder journal remains available for retry.

## Create database roles

On a fresh database, connect as a database administrator and create separate
migration and runtime logins. Set distinct passwords interactively with
`\password` so credentials do not enter shell history:

Run the [database-role script](../../examples/docs/database-roles.psql) in
`psql` as the database administrator. It prompts for both passwords.

<<< ../../examples/docs/database-roles.psql{sql}

If your managed PostgreSQL service creates roles and databases separately, use
its equivalent commands. The chart migration Job uses the DDL-capable login.
The API uses the restricted runtime login.

## Prepare secrets and values

Generate the credential pepper and worker shared secret, then save the values
in a private directory outside the checkout. Keep the pepper stable across
releases and include it in your recovery plan. The API requires
`ANALYSIS_WORKER_SECRET` even when the optional analysis worker is disabled.

```sh
umask 077
openssl rand -hex 32
openssl rand -hex 32
```

Create `server.env` with these keys and your deployment's values:

```dotenv
DATABASE_URL=postgresql://proctoring_runtime:URL_ENCODED_PASSWORD@db.example.com:5432/proctoring?sslmode=verify-full
SESSION_CREDENTIAL_PEPPER=REPLACE_WITH_FIRST_GENERATED_VALUE
ANALYSIS_WORKER_SECRET=REPLACE_WITH_SECOND_GENERATED_VALUE
S3_ENDPOINT=https://objects.example.com
S3_REGION=us-east-1
S3_ACCESS_KEY_ID=REPLACE_WITH_BUCKET_KEY_ID
S3_SECRET_ACCESS_KEY=REPLACE_WITH_BUCKET_SECRET
S3_BUCKET=proctoring-evidence
LIVEKIT_URL=wss://live.example.com
LIVEKIT_API_KEY=REPLACE_WITH_LIVEKIT_KEY
LIVEKIT_API_SECRET=REPLACE_WITH_LIVEKIT_SECRET
```

Create `migration.env` with only the migration connection:

```dotenv
DATABASE_URL=postgresql://proctoring_migrator:URL_ENCODED_PASSWORD@db.example.com:5432/proctoring?sslmode=verify-full
```

Copy [the Helm values starter](../../examples/docs/helm-values.yaml) to a
private working directory. Set the actual OIDC issuer, audience, JWKS URL,
ingress hostname, ingress class, and TLS Secret name. The desktop OIDC client
must use Authorization Code with PKCE. Set the claim path to match the
provider. The default is `ext.proctoring`.

Create the namespace and provision the TLS Secret referenced in your values.
Use your certificate controller or run these commands with your certificate
and key files.

```sh
kubectl create namespace proctoring
kubectl -n proctoring create secret tls proctoring-ingress-tls \
  --cert=/secure/path/fullchain.pem --key=/secure/path/privkey.pem
```

The deploy helper applies the runtime and migration Secrets from the private
env files.

## Install and verify

From the repository root, run the deploy and verification helpers. Set
`KUBE_CONTEXT` to the intended context, `VALUES_FILE` to your edited values,
`SERVER_ENV_FILE` and `MIGRATION_ENV_FILE` to the private files, and
`API_ORIGIN` to the HTTPS ingress origin:

```sh
KUBE_CONTEXT=production \
VALUES_FILE=/secure/path/proctoring-values.yaml \
SERVER_ENV_FILE=/secure/path/server.env \
MIGRATION_ENV_FILE=/secure/path/migration.env \
examples/docs/deploy

KUBE_CONTEXT=production API_ORIGIN=https://proctoring.example.com examples/docs/verify
```

The deploy helper installs chart `0.1.7` from GHCR and waits for the API and
migration hook. It does not create or change the database, bucket, identity
provider, or LiveKit resources. Authenticate Helm and configure Kubernetes
image-pull credentials first if GHCR access is private. Review the
[release manifest](../reference/downloads.md) for the published chart and image digests.
The helper creates Secrets named `proctoring-server-secrets` and
`proctoring-migration-secrets`, matching the starter values. If your values use
other names, set `SERVER_SECRET_NAME` and `MIGRATION_SECRET_NAME` when running
the helper. It passes those names to both Kubernetes and Helm.

`/healthz` confirms the process is alive. `/readyz` confirms PostgreSQL
connectivity. Then follow the [host integration](../integrate/connect-identity-provider.md)
and [desktop setup](../record/install-desktop.md) tasks to submit and review a synthetic
recording. For network paths, metrics, upgrades, and recovery, see
[Operate and recover](operate-and-recover.md).

CI tests a packaged chart in a disposable KinD cluster. It checks the image
digests, applies both migration histories with separate database roles, and
retries an expired worker lease. After changing the API concurrency setting
and rolling back, it checks the migration histories and completed job again.
For a rollback across versions, follow the
[recovery rehearsal](operate-and-recover.md#retention-and-rollback-rehearsal).

Before production, complete the [release verification requirements](../reference/verification.md).
The published v0.1.7 prerelease has virtual source coverage only. Physical
devices still need verification. The hosted recording test measures functional behavior only.

## BelOAI production on FRA1

Run production migrations and deployments manually on FRA1 from a trusted
repository checkout. Obtain a fresh `fra1-production-v3` approval from the
[protected qualification workflow](https://github.com/BelOAI/proctoring/blob/main/scripts/production/README.md).
The offline CI rehearsal uses disposable keys and simulated cluster operations.
The helper runs `scripts/production/gate.py` again before each migration.
Keep `gate.py`, `staging.py`, `pilot.py` and `publication.py` together in that
trusted checkout. Earlier approval formats require fresh qualification.
Install Python 3, OpenSSL, `jq`, `sha256sum` and `curl` alongside Helm and
`kubectl`. Download the published chart package and compare its SHA-256 with
the release record. Keep the private production values outside the checkout.
Include the following Gateway and identity settings in the values file.

```yaml
gateway:
  enabled: true
  hostname: proctoring.beloai.by
  name: public
  namespace: gateway
  clusterIssuer: letsencrypt
oidc:
  issuer: https://auth.beloai.by/ory/hydra/public
  audience: beloai-proctoring
  jwksUrl: https://auth.beloai.by/ory/hydra/public/.well-known/jwks.json
```

Create the proctoring namespace and separate runtime and migration Secrets.
Confirm that the public Gateway accepts a ListenerSet from that namespace.
Keep the chart's migration templates enabled.

Before requesting [protected production qualification](https://github.com/BelOAI/proctoring/blob/main/scripts/production/README.md),
compute the SHA-256 of the exact private values file locally. Supply only its
digest as `values_sha256`. The chart digest, values digest, Kubernetes context,
namespace and Helm release name must match the approved candidate. Editing
the file, even to change whitespace, requires new approval.

After collection and approval, copy `approval.json` and its detached signature
`approval.json.sig` into the same directory on FRA1. Set `APPROVAL_FILE` to
the absolute path to the JSON. Set `APPROVAL_PUBLIC_KEY` to the local path
of the trusted operator public key, provisioned independently of the approval
download. Keep the private signing key in the protected approval environment.
An evaluation prerelease or pending lab request cannot authorize either command.

From the trusted checkout root, replace the example paths, target and digest
with the approved values. Run the migration first and review its logs before
deploying.

```sh
export KUBE_CONTEXT=production
export NAMESPACE=proctoring
export RELEASE_NAME=proctoring
export VALUES_FILE=/secure/path/proctoring-values.yaml
export CHART_PACKAGE=/secure/path/proctoring-verified.tgz
export CHART_SHA256='REPLACE_WITH_PUBLISHED_CHART_SHA256'
export APPROVAL_FILE=/secure/path/approval.json
export APPROVAL_PUBLIC_KEY=/etc/proctoring/approval-public.pem
sha256sum "$CHART_PACKAGE" "$VALUES_FILE"
examples/docs/fra1-release migrate
```

The helper verifies the signature, expiry, target, files and rendered image
references before creating migration jobs. The deploy command waits for those
jobs, checks approval again and runs Helm with `--no-hooks`. If verification
fails, stop and resolve the mismatch or obtain a fresh approval.

```sh
examples/docs/fra1-release deploy
```

Save the migration job logs, the schema versions, and the deployed Helm revision
with the release record. Rehearse legacy data import on a restored copy before
authorizing a production import. Keep the legacy database and evidence objects
available until reconciliation and historical playback have passed. Roll back
the standalone Helm release directly from FRA1 only after checking that the
previous image supports the applied schema.
