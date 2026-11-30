# BeloAI integration contract

This repository defines generic toolkit behavior. BeloAI maps its own
authorization policy into the token claim and keeps names, contest routes,
eligibility and final adjudication in its application.

## OIDC entitlement

The API accepts a configured claim location (default `ext.proctoring`) with
`schema_version: 1`. The claim contains an entitlement identifier, operation
scopes, recording or collection references, policy version, and authoritative
recording, upload and retention deadlines. `docs/oidc-claims.md` describes the
shape and validation rules.

BeloAI must derive participant entitlements from its existing eligibility
checks and bind the recording reference to the authenticated subject. Reviewer
entitlements name the recordings or collections they can review. Never derive
authority from a desktop request body. The consent flow must add this claim to
the access token. When authorization changes, obtain a fresh authorization:
refresh tokens can preserve the prior consent-session claims.

The BeloAI host must implement a trusted Platform entitlement-preparation
endpoint and call it from Hydra consent. This repository does not change or
claim to deploy that host flow. BeloAI should launch the Tauri app with
`proctoring://launch?tour_id=<uuid>`; the desktop passes that selector as
`proctoring_tour_id` in the OAuth authorization request; consent reads it from
Hydra's Admin API `request_url`. Platform must resolve the authenticated
subject, recheck participant eligibility and the active recording window, and
derive the claim. The selector is a request and grants no authority by itself.

### Platform entitlement-preparation API

BeloAI must implement this host-side contract; this repository does not contain
or deploy the Platform service. The request and response schema are also
available in [`platform-entitlements.openapi.yaml`](platform-entitlements.openapi.yaml).
Hydra consent calls it only after resolving the
consented identity from Hydra's Admin API. The browser-supplied tour selector is
an eligibility lookup hint and is never accepted as proof of eligibility.

```http
POST /internal/proctoring/v1/entitlements/prepare
Authorization: <service credential>
Content-Type: application/json

{
  "subject": "hydra-validated-subject",
  "tour_id": "94bf5865-a762-42e4-bebb-5a8adf48fc67"
}
```

The Platform service must resolve the subject's current registration, consent,
eligibility and active recording window, then resolve that window's season
retention deadline. Return `200` with the version 1 participant entitlement
suitable for `ext.proctoring.entitlements`; return `403` with a typed
`ineligible` or `recording_closed` denial; return `503` with
`retention_unavailable` when season retention cannot be resolved safely. For
example, a successful response is:

```json
{
  "schema_version": 1,
  "entitlements": [{
    "id": "opaque-entitlement-reference",
    "kind": "participant",
    "host_reference": "opaque-host-mapping-key",
    "session_id": null,
    "collection_id": "94bf5865-a762-42e4-bebb-5a8adf48fc67",
    "scopes": ["session:create", "session:write", "evidence:write"],
    "capture_policy_version": 1,
    "recording_deadline": 1790000000,
    "upload_deadline": 1790604800,
    "retention_deadline": 1795000000
  }]
}
```

The returned
`recording_deadline` is authoritative and immutable for the entitlement. Set
`upload_deadline` to exactly `recording_deadline + 604800` seconds (seven days).
If the retention deadline is absent, or is earlier than the upload deadline,
return `retention_unavailable`; never silently shorten the upload window. Set
`retention_deadline` to the resolved season retention boundary. Include only
toolkit scopes allowed by current host policy and an opaque `host_reference`
for mapping the eventual toolkit session to the host's contest/stage record.

Protect the endpoint with an authenticated service-to-service credential and
restrict its caller to the Hydra consent service. Do not trust a subject or
eligibility assertion from the desktop or browser. These host-side changes
remain required and unimplemented in this repository; do not treat them as
deployed behavior.

The participant entitlement may include an opaque `host_reference`. The
server copies only this signed claim value into the durable `session.admitted`
change event so BeloAI can correlate a newly generated toolkit session UUID
with its contest/stage projection. Keep the reference opaque and free of direct
participant data. If the host does not provide it, persist the mapping in the
trusted admission broker.

Suggested issuer mapping:

| Toolkit scope | BeloAI policy decision |
| --- | --- |
| `session:create` | Participant is eligible for the active contest and recording; required at admission |
| `session:write` | Participant owns the admitted recording; required for session operations |
| `evidence:write` | Participant may register/upload evidence objects |
| `review:read` | Reviewer is assigned to the recording or collection |
| `review:annotate` | Reviewer may add annotations to the authorized recording |
| `live:view` | Reviewer may start, renew and release a live viewing lease |
| `live:publish` | Admitted participant may publish live media while a reviewer lease exists |
| `analysis:process-risk` | Host policy explicitly authorizes bounded process snapshot checks for the admitted client; any exact-basename rules and cadence are supplied in the entitlement |
| `projection:read` | Host service may consume changes for the named collection |
| `session:revoke` | Host service may revoke the named session |

The names above are toolkit scopes; BeloAI owns the mapping from its roles and
authorization graph. Do not copy toolkit grants into a browser-visible
participant token unless the user is entitled to that operation.

## Client and host responsibilities

- Build the desktop with toolkit packages pinned to one compatibility manifest.
  BeloAI supplies logo, colors, OIDC issuer/client ID, API URL, the selected
  tour ID from the eligible contest route, and update channel through the host
  launch context; it then signs and promotes the artifact. The tour ID is only
  an authorization hint forwarded to Hydra. The signed subject-bound claim
  remains the authority, and the API validates it during admission.
- Never patch the toolkit implementation into the BeloAI repository. Report
  integration gaps upstream and pin an immutable release.
- Replace worker RPC/NATS calls with the generated SDK and per-collection
  cursor-based change feed. Store each collection's latest cursor durably and
  acknowledge a page only after the local projection transaction commits.
- Embed the React review components where appropriate, while BeloAI retains
  participant names, olympiad navigation and final adjudication.
- Do not dual-write a session to the old worker and replacement service.

## Expected host configuration

The deployment supplies the OIDC issuer, audience, JWKS URL, allowed signing
algorithms, claim location, entitlement schema version, API URL, storage
configuration, and LiveKit endpoint/credentials. Secrets are injected by the
host platform and are not committed in this repository. `docs/openapi.yaml`
is the canonical wire contract.

