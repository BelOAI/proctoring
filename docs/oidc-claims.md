# Host OIDC entitlement contract

The toolkit validates a signed JWT access token from your OpenID Connect
provider. It checks expiry, subject, issuer, audience, key ID, and signature
against cached JWKS. Configure an RSA algorithm allowlist (RS256 by default).
The server supports RS256, RS384, and RS512. The default claim path is
`ext.proctoring`. A version 1 claim contains 1–256 entitlements with unique
IDs of up to 128 bytes. The server verifies host tokens locally and uses
the admitted session credential for participant operations after admission.

For a full assessment with reviewer and service grants, see the
[platform integration guide](platform-integration.md). The optional
[Hydra reference service](../services/platform-entitlements/README.md)
can prepare a participant claim from a trusted eligibility projection.

The following illustrates the participant claim inside the access token.
Generate fresh Unix epoch-second deadlines at issuance.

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
          "version": "assessment-policy-v1",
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

For participants, set `session_id` to `null` and provide the collection UUID,
a positive capture policy version, and exactly
`upload_deadline = recording_deadline + 604800` seconds. The recording
deadline must be in the future at initial admission. Reject issuance if
`retention_deadline` is earlier than `upload_deadline`. Grant
`session:create` and `session:write` for admission and `evidence:write` for
uploading evidence.

Include `live:publish` only when host policy permits on-demand participant
publishing. Persist the UUID `idempotency_key` before requesting admission.
Reuse it if the response is lost. A valid retry for the same subject and
entitlement returns the original session ID and credential. Reuse for a
different entitlement is rejected.

`host_reference` is optional, signed host-owned opaque data for correlating the
new session with an assignment or existing host projection. It is copied to
the durable `session.admitted` change event and compared on idempotent retries.
Do not put participant names, email addresses, or authorization secrets in it.
If absent, the host must persist the mapping when it brokers admission.

Reviewer claims use `kind: "reviewer"` and the relevant `review:read`,
`review:annotate`, and `live:view` scopes. Bind a grant to one explicit
`session_id`, or set `session_id` to `null` for the named collection.
The server verifies that the grant's collection matches the session.
The JWT expiry bounds reviewer access. Use separate operational grants for
`retention:read`, `audit:read`, and `session:revoke` and scope them to the
intended session or collection. A projection grant uses `projection:read`
for one collection. Playback URLs are capped at five minutes and by the
access token expiry and the stored retention deadline.

Participant claims may include an optional `process_risk_policy`. If present,
the entitlement must also include `analysis:process-risk`; admission validates
the policy and persists it with the immutable session binding. The admitted
session capability endpoint returns it only to that session's credential;
the admission response also returns the immutable policy so the desktop can
cache it with the session credential and continue through later OIDC/API
outages.
The serialized policy is at most 2,048 bytes so supported OS credential stores
can cache it; oversized policies are rejected during admission. The policy has
a host-selected interval from 30 to 3,600 seconds, 1–128 uniquely identified
rules, and at most 2,048 unique exact executable basenames in total. Names cannot contain paths, wildcards,
arguments, process IDs, or window titles. The client reports only policy
matches, the policy version and explicit partial/unavailable states; it
discards unmatched process names. A missing policy means the detector is
unavailable. Derive rule lists from trusted host policy and use a reported
match as a review signal.

Issued claims are snapshots. Start fresh authorization when policy or
entitlement changes need to reach the desktop client.
Session credentials returned by admission remain usable through the upload
deadline during an OIDC outage. Revocation blocks subsequent toolkit API
operations, emits a durable change event, and requests removal of active
LiveKit participants; a lease worker retries removals if LiveKit is unavailable.
Previously issued signed object URLs remain valid until their own expiry.

For optional live-view scopes and the versioned `live_media_policy` field,
see [live-view leases](live-view-leases.md).
