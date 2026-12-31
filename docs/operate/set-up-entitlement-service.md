# Set up the entitlement service

The optional Platform entitlement API prepares participant claims for a
trusted Hydra consent hook. It reads a host-owned eligibility projection. It
does not determine eligibility or create projection rows. Keep this API private
to Hydra and the trusted database writer.

## Prepare the host projection

The host integration must populate `platform_proctoring_eligibility` with the
resolved subject, tour and collection IDs, opaque host reference, eligibility,
consent timestamps, recording window, retention deadline, scopes, and capture
policy. The service derives the upload deadline as seven days after the
recording deadline and denies missing or insufficient retention. Do not put
participant names, email addresses, or other personal data in
`host_reference`.

## Create separate database credentials

Use the host platform's PostgreSQL database and create a runtime account with
read-only access to the eligibility projection. Create a separate migration
account for the chart's pre-install/pre-upgrade Job. Grant runtime access to
only the projection fields needed by the API. The migration account needs DDL
access to the entitlement schema. Do not give the runtime account migration
privileges.

The reference migration creates `platform_proctoring_eligibility` in the
`public` schema. Keep schema ownership with the migration role, grant the
service runtime role schema `USAGE` and table `SELECT`, and grant the migration
role schema `CREATE`. Preserve the host writer's separate `INSERT`/`UPDATE`
authority. For example, after creating the roles and database:

```sql
GRANT CONNECT ON DATABASE platform TO entitlement_migrator, entitlement_runtime;
\connect platform
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT USAGE, CREATE ON SCHEMA public TO entitlement_migrator;
GRANT USAGE ON SCHEMA public TO entitlement_runtime;
ALTER DEFAULT PRIVILEGES FOR ROLE entitlement_migrator IN SCHEMA public
  GRANT SELECT ON TABLES TO entitlement_runtime;
```

If the migration has already run, grant runtime `SELECT` on
`platform_proctoring_eligibility` explicitly. Keep the host writer's
`INSERT`/`UPDATE` privileges separate from both service roles.

## Configure Hydra and the Helm release

Generate a random service token of at least 32 bytes and configure it in the
Hydra hook and the service runtime Secret. Hydra must send only its resolved
authenticated `subject` and a `tour_id` lookup hint. It must bind the returned
claims to that same subject when issuing the access token.

Create runtime and migration env files outside the checkout:

```dotenv
# entitlement-runtime.env
DATABASE_URL=postgresql://entitlement_runtime:URL_ENCODED_PASSWORD@host-db.example.com:5432/platform?sslmode=verify-full
HYDRA_CONSENT_SERVICE_TOKEN=REPLACE_WITH_RANDOM_SECRET_AT_LEAST_32_BYTES
```

```dotenv
# entitlement-migration.env
DATABASE_URL=postgresql://entitlement_migrator:URL_ENCODED_PASSWORD@host-db.example.com:5432/platform?sslmode=verify-full
```

Create distinct Secrets:

```sh
kubectl -n proctoring create secret generic proctoring-platform-entitlements-secrets \
  --from-env-file=/secure/path/entitlement-runtime.env
kubectl -n proctoring create secret generic proctoring-platform-entitlements-migration-secrets \
  --from-env-file=/secure/path/entitlement-migration.env
```

Enable the service in the chart values:

```yaml
platformEntitlements:
  enabled: true
  existingSecret: proctoring-platform-entitlements-secrets
  migrations:
    enabled: true
    existingSecret: proctoring-platform-entitlements-migration-secrets
```

Use the same chart version as the API. This example uses the published evaluation release.

```sh
helm upgrade --install proctoring oci://ghcr.io/beloai/charts/proctoring \
  --version 0.1.7 --namespace proctoring --values /secure/path/proctoring-values.yaml \
  --wait --timeout 10m
kubectl -n proctoring rollout status deployment/proctoring-platform-entitlements --timeout=2m
```

The chart keeps the Service at `ClusterIP`. Do not add a public ingress route.
Use a private network path from Hydra. The service's `/healthz` checks process
liveness and `/readyz` checks PostgreSQL connectivity. A ready service does not
prove the projection is current. Verify a consent-flow response using synthetic
test data before enabling it for participants. See the [API contract](../platform-entitlements.openapi.yaml)
and [host claim contract](../reference/claims-and-scopes.md).

## Configure input requirements

Apply the eligibility and server migrations before emitting the optional
`device_policy` claim. The trusted host can set the same JSON object on a
participant's eligibility row. For example, this policy allows a missing
microphone and permits recording when an additional reviewed input becomes
unavailable.

```json
{
  "require_camera": true,
  "require_microphone": false,
  "strict": false
}
```

Each omitted field defaults to true. Only booleans are accepted. The service
rejects unknown fields. All active displays remain mandatory. An organizer
cannot grant live publication or server analysis by relaxing device rules.
Admission binds the resolved values to the session and rejects a retry with a
different policy. Use upgraded clients for nondefault settings. Older clients
may reject unfamiliar fields.

Strict mode blocks a changed input inventory. Permissive mode requires the
remaining inputs to satisfy the minima. A new device requires a fresh review.
A skipped input at preflight produces a `capture.input_skipped` event with
hashed identifiers. A permission or discovery error can still prevent Start.
Windows and Linux can still block on a busy input discovered only while opening
a capture stream.
