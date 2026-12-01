# Platform entitlement API

This is a standalone reference service for the trusted Platform endpoint
Hydra calls during consent:

```text
POST /internal/proctoring/v1/entitlements/prepare
```

It accepts only the resolved OIDC `subject` and a `tour_id` lookup hint. The
caller cannot provide eligibility, collection references, scopes, capture
policy, or deadlines. The service looks those values up in the normalized
`platform_proctoring_eligibility` table and denies records without current
eligibility or participant consent.

The service derives the authoritative upload deadline as:

```text
upload_deadline = recording_deadline + 604800 seconds
```

Issuance requires a season retention deadline at or after the derived upload
deadline. Missing or too-short retention fails closed with
`503 retention_unavailable`; a client cannot override the deadline. Recording
eligibility ends at the exclusive recording deadline.

## Platform integration boundary

The table is a normalized projection, not an olympiad rules engine. A trusted
Platform adapter must populate it from the live registration, consent,
eligibility, contest/stage collection, capture policy, active recording window,
and season retention source. This repository does not connect to, inspect, or
write the existing BeloAI database. Production Platform/Hydra integration is
still a host-side migration task.

Populate or update a row through a separately authorized Platform database
writer. The API process itself only reads policy rows; its database identity
also needs migration privileges because startup applies the embedded SQLx
migrations. A deployment may instead run migrations as a dedicated job before
starting the service and remove DDL privileges from the runtime role. Current
consent is represented by `consented_at` being later than
`consent_revoked_at`, or by a non-null `consented_at` with no revocation.
Clearing consent or advancing the revocation timestamp blocks subsequent
claims; a later consent timestamp re-enables issuance. The
normalized fields include `subject`, `tour_id`, `collection_id`, opaque
`host_reference`, `eligible`, `consented_at`, `recording_opens_at`,
`recording_deadline`, `retention_deadline`, `scopes`,
`capture_policy_version`, and optional serialized risk/live-media policies.
Never put names, email addresses, or other participant data in
`host_reference`.

The API authenticates callers with `HYDRA_CONSENT_SERVICE_TOKEN` (minimum 32
bytes); it hashes the configured secret and compares request digests in
constant time. Keep this credential in the host service secret store and do
not expose the endpoint to browsers or desktop clients. `subject` must come
from Hydra's authenticated identity, not from a browser-supplied claim. The
Hydra consent flow still must verify the same `sub` when signing the resulting
access token and request fresh authorization after entitlement changes.

## Run

Required environment:

```text
DATABASE_URL=postgresql://...
HYDRA_CONSENT_SERVICE_TOKEN=<at least 32 random bytes>
BIND_ADDRESS=0.0.0.0:8080 # optional
```

By default the service applies embedded SQLx migrations on startup. Production
charts should run the one-shot `migrate` command with a DDL-capable secret, then
set `SKIP_MIGRATIONS=true` in the runtime container. The migration command
requires only `DATABASE_URL`, applies the same embedded SQLx migration set,
exits 0 after success, and exits non-zero on connection or migration failure;
it does not load the Hydra service token or start HTTP endpoints. With
`SKIP_MIGRATIONS=true`, `/readyz` still verifies PostgreSQL connectivity but
does not assert that migrations were applied. `/healthz` is a liveness check.
Run the service with
`cargo run --locked --manifest-path services/platform-entitlements/Cargo.toml`.
Run migrations with
`cargo run --locked --manifest-path services/platform-entitlements/Cargo.toml -- migrate`.
Build its container with the repository root as the Docker context and this
service's Dockerfile.

Immutable release tags publish `proctoring-platform-entitlements` as a
multi-architecture GHCR image with provenance, SBOM, and an attested digest.
Pin that digest in the host deployment. The chart's optional entitlement
component must use the Platform eligibility projection and a Hydra-only service
credential; keep it disabled where that trusted projection is not configured.

## API behavior

- Missing registration, missing consent, or ineligible registration returns
  `403 {"error":"ineligible"}`.
- Before the recording window opens or at/after its exclusive deadline returns
  `403 {"error":"recording_closed"}`.
- Unresolved or insufficient season retention returns
  `503 {"error":"retention_unavailable"}`.
- Database errors or invalid trusted policy rows return
  `503 {"error":"platform_unavailable"}`.
- Missing or invalid service credentials return `401`; invalid request shape
  returns `400`.

The response is a version-1 `ext.proctoring` claim payload. The caller is
responsible for placing it in the authorized Hydra access-token custom claims
and binding the signed token's standard `sub` to the resolved subject.
