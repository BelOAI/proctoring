# Claims and scopes

The server checks access-token issuer, audience, subject, expiry, key ID, and signature against the configured JWKS. Configure an RSA algorithm allowlist. The default is RS256. The other supported algorithms are RS384 and RS512.

## Choose a grant

| Principal | Required values | Scopes |
| --- | --- | --- |
| Participant | `kind: participant`, a collection UUID, and `session_id: null` | `session:create`, `session:write`, and `evidence:write` |
| Reviewer | `kind: reviewer`, a collection UUID, and the assigned session UUID or `null` for collection-wide access | `review:read`. Add `review:annotate` if the reviewer can submit notes. |
| Projection service | `kind: service` and the collection UUID | `projection:read` |
| Analysis writer | `kind: analyzer` or `analysis` and the assigned session or collection | `analysis:write`. Grant playback and retention reads separately when the analysis tool requires them. |

Bind each grant to the subject authenticated by the identity provider. Issue the grant in a signed JWT access token at `ext.proctoring` unless you set a different path in both the API and desktop builds. A version 1 claim contains one to 256 entitlements with unique IDs of up to 128 bytes.

## Set participant deadlines

Use Unix epoch seconds. Set a future `recording_deadline` and a positive `capture_policy_version`. Set `upload_deadline` to `recording_deadline + 604800` and set `retention_deadline` no earlier than the upload deadline. Use an opaque `host_reference` when your platform needs to match the admission event to an assignment.

The admitted session credential authorizes participant operations through the upload deadline, including through a later OIDC outage. Revocation blocks new toolkit operations. Existing signed playback URLs expire on their own deadline. The server caps each URL at five minutes and shortens that interval when token expiry or evidence retention comes first.

## Grant optional capabilities

Grant `live:publish` and `live:view` only for participants and reviewers whose assessment policy allows live viewing. Configure publisher sources separately through `live_media_policy`. See [enable live viewing](../integrate/enable-live-viewing.md). Add `analysis:process-risk` to a participant only when issuing a trusted `process_risk_policy`. Process rules use exact executable basenames and the client reports matches.

Use separately scoped `retention:read`, `audit:read`, and `session:revoke` grants for operational access. See [OpenAPI operations and payloads](api.md) and [identity provider configuration](../integrate/connect-identity-provider.md).
