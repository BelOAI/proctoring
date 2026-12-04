# Trusted participant entitlement builder

`proctoring-entitlements` is a host-side reference crate for constructing the
toolkit's version-1 `ext.proctoring` participant claim after the host has
already authenticated the subject and evaluated eligibility, assessment policy,
recording authority, capture policy, and retention.

It does not make those decisions. The caller must supply values from trusted
host state, including an authorized `collection_id`, an opaque
`host_reference`, and the absolute `recording_deadline` and
`retention_deadline`. The crate validates the subject, references, supported
participant scopes, deadline ordering, and capture-policy version.

For process-risk sampling, the host may also supply a version-1
`process_risk_policy`. The policy is accepted only when the entitlement also
grants `analysis:process-risk`; that scope is rejected when no policy is
present. Use a 1–64 byte ASCII-token version and rule IDs, 1–128 rules with
case-insensitively unique IDs, exact executable basenames, a 30–3,600 second
sampling interval, and at most 2,048 serialized JSON bytes. The server
validates the complete policy at admission. Policy selection remains a host decision.

For live review, the host may provide `live_media_policy` only with the
`live:publish` scope. With that scope and no explicit policy, current admission uses the default
source allowlist described in [live-view leases](live-view-leases.md). The
allowlist must contain `screen_share`, use a positive version, and contain no
duplicate sources. Optional `microphone`, `camera`, or `system_audio` sources
are not published merely because they are in the host allowlist: the
participant must separately consent for the exact admitted session and policy
version, and the server removes the active publisher when that consent is
revoked. Recording capture permissions do not imply live-publication consent.

The builder deliberately has no `upload_deadline` input. It derives:

```text
upload_deadline = recording_deadline + 7 days
```

The server enforces this seven-day window at participant admission. Set the
retention deadline at or after the derived upload deadline.

The result carries the trusted OIDC subject alongside the claim. The caller
places `subject` in the signed JWT's standard `sub` claim and uses
`hydra_access_token_claims()` for Hydra's custom access-token claim object.
For another issuer, insert the same claim at its configured path. In all
cases, bind the signed subject to the identity used to build the policy. The
default claim shape is shown below.

```json
{
  "ext": {
    "proctoring": {
      "schema_version": 1,
      "entitlements": [{
        "id": "host-generated-opaque-id",
        "kind": "participant",
        "host_reference": "opaque-recording-map",
        "session_id": null,
        "collection_id": "00000000-0000-0000-0000-00000000002a",
        "scopes": ["analysis:process-risk", "evidence:write", "live:publish", "session:create", "session:write"],
        "capture_policy_version": 3,
        "recording_deadline": 1900000000,
        "upload_deadline": 1900604800,
        "retention_deadline": 1900604860,
        "process_risk_policy": {
          "version": "host-policy-2026-01",
          "snapshot_interval_secs": 60,
          "rules": [{ "id": "rule-1", "executable_names": ["example-tool.exe"] }]
        },
        "live_media_policy": {
          "version": 1,
          "allowed_sources": ["screen_share", "microphone"]
        }
      }]
    }
  }
}
```

Participant entitlements are collection-bound and have `session_id: null`; the
toolkit creates a new recording session during admission. The host remains
responsible for correlating that new session via `host_reference` or its own
durable projection mapping. Never construct this policy from desktop-supplied
references or deadlines.

Run the focused builder checks with `cargo test -p proctoring-entitlements`.
