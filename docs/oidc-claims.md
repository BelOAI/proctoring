# Host OIDC entitlement contract

The toolkit validates the host access token locally using the configured issuer,
audience, an explicit configured RSA signing algorithm allowlist (RS256 by
default), and cached JWKS. The current server supports RS256, RS384 and RS512.
The claim location is the Hydra JWT access-token extension `ext.proctoring`.
The object is versioned and contains an `entitlements` array. Tokens are not
introspected for each admitted-session request.

The host issues a participant entitlement before session admission:

The reference Platform entitlement endpoint and normalized projection are
implemented in [`services/platform-entitlements`](../services/platform-entitlements/README.md).
It accepts only a Hydra service bearer and derives `upload_deadline` as the
recording deadline plus seven days. BeloAI must still project current
eligibility, consent, recording-window, collection, and season-retention state
into that service and call it from the Hydra consent flow. The reference
service is not connected to the existing BeloAI database.

```json
{
  "ext": {
    "proctoring": {
      "schema_version": 1,
      "entitlements": [{
        "id": "opaque-entitlement-reference",
        "kind": "participant",
        "host_reference": "opaque-host-mapping-key",
        "session_id": null,
        "collection_id": "94bf5865-a762-42e4-bebb-5a8adf48fc67",
        "scopes": ["session:create", "session:write", "evidence:write", "live:publish", "analysis:process-risk"],
        "capture_policy_version": 1,
        "process_risk_policy": {
          "version": "contest-policy-2026-01",
          "snapshot_interval_secs": 60,
          "rules": [{
            "id": "restricted-tool-policy-rule",
            "executable_names": ["example-tool.exe"]
          }]
        },
        "recording_deadline": 1790000000,
        "upload_deadline": 1790604800,
        "retention_deadline": 1795000000
      }]
    }
  }
}
```

For BeloAI participant entitlements, set `upload_deadline` exactly seven days
after `recording_deadline`. If the resolved season `retention_deadline` is
earlier than that, reject entitlement preparation instead of shortening the
upload window. This anchors the legacy seven-day participant grant duration to
the end of the allowed recording window and gives each admitted session the
same full post-recording recovery period.

Include `live:publish` only when host policy permits on-demand participant
publishing. Admission requests also include a UUID `idempotency_key`. The desktop/host must
persist and reuse it if the response is lost; the same subject and entitlement
then receive the original session ID and credential. Reusing the key for a
different entitlement is rejected.

`host_reference` is optional, signed host-owned opaque data for correlating the
new session with a contest, stage, or existing host projection. It is copied to
the durable `session.admitted` change event and compared on idempotent retries.
Do not put participant names, email addresses, or authorization secrets in it.
If absent, BeloAI must persist the mapping when it brokers admission.

Review or revocation entitlements identify the authorized session or collection
and grant the necessary read or revoke scope. The server binds each new session
to the access token subject and collection. Client-provided entitlement IDs
select a claim; they do not create authority.

Reviewer claims use `kind: "reviewer"` and only the required `review:read`,
`review:annotate`, and optional `live:view` scopes. Bind a grant either to one explicit `session_id` or
set `session_id` to `null` for the named collection. In both cases the server
checks that the collection matches the stored session. A reviewer grant must
not include participant `session:create`, `session:write`, or `evidence:write`
scopes. The JWT expiry bounds reviewer access; BeloAI's default reviewer token
grant is one hour. Operational entitlements may include `retention:read` or
`audit:read`, scoped to a session or collection; ordinary reviewer claims do
not receive these scopes by default. Playback URLs are capped at five minutes,
the access token expiry, and the stored retention deadline.

Participant claims may include an optional `process_risk_policy`. If present,
the entitlement must also include `analysis:process-risk`; admission validates
the policy and persists it with the immutable session binding. The admitted
session capability endpoint returns it only to that session's credential;
the admission response also returns the immutable policy so the desktop can
cache it with the session credential and continue through later OIDC/API
outages.
The serialized policy is at most 2,048 bytes so supported OS credential stores
can cache it; oversized policies are rejected during admission. The policy has
a host-selected interval from 30 to 3,600 seconds, 1–128 uniquely identified rules, and exact executable basenames only. Rule lists are
bounded to 2,048 unique names total. Names cannot contain paths, wildcards,
arguments, process IDs, or window titles. The client reports only policy
matches, the policy version and explicit partial/unavailable states; it
discards unmatched process names. A missing policy means the detector is
unavailable and creates no inferred rules. BeloAI must derive any rule list
from trusted host policy; the toolkit does not define prohibited applications
or treat a match as a human conclusion.

Hydra consent claims are snapshots. BeloAI must start a fresh authorization
flow when policy or entitlement changes need to reach the desktop client.
Session credentials returned by admission remain usable through the upload
deadline during an OIDC outage. Revocation blocks subsequent toolkit API
operations, emits a durable change event, and requests removal of active
LiveKit participants; a lease worker retries removals if LiveKit is unavailable.
Previously issued signed object URLs remain valid until their own expiry.
