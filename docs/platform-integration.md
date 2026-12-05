# Integrate a custom platform

Your platform decides who may record, what they may capture, and who may review.
It issues signed, scoped grants with those decisions. Proctoring Toolkit owns
admitted session state, evidence storage workflows, and the review API. Start
with a deployed [Helm release](deploying.md#kubernetes-quickstart) and the
[configured desktop app](../desktop/README.md#connect-to-your-deployment).

## Configure the issuer and map your assessment

Choose one stable collection UUID per assessment or assessment window. Keep a
mapping from that UUID to your platform's record. Use a separate stable,
opaque reference for a participant's assignment when you need to associate it
with a toolkit-generated session ID.

Your issuer's trusted customization hook should derive each grant from the
authenticated subject and current platform policy. For participants, check
eligibility, consent, and the recording window before minting the grant. For
reviewers, check their session or collection assignment. Issue projection
grants to the backend service account that consumes the change feed. Place the
versioned claim in the **JWT access token** with the configured `iss` and
`aud`, a subject in `sub`, an expiry in `exp`, and a signing key ID in the
JWT header. [OIDC entitlement reference](oidc-claims.md)

The following server-side JavaScript builds role-specific claim payloads for a
test assessment. In an issuer hook, get the IDs and deadlines from your
authorization store, select the payload for the authenticated principal, and
let the issuer sign only that principal's access token. Do not give a
participant token the reviewer or projection grants. A runnable host example
is in [integration-example.md](integration-example.md).

```js
export function assessmentClaims(collectionId, assignmentRef, recordingDeadline, retentionDeadline) {
  const uploadDeadline = recordingDeadline + 7 * 24 * 60 * 60;
  if (retentionDeadline < uploadDeadline) {
    throw new Error("Retention must cover the full upload window");
  }
  const common = {
    session_id: null,
    collection_id: collectionId,
    capture_policy_version: 1,
    recording_deadline: recordingDeadline,
    upload_deadline: uploadDeadline,
    retention_deadline: retentionDeadline,
  };
  const wrap = (entitlement) => ({
    ext: { proctoring: { schema_version: 1, entitlements: [{ ...common, ...entitlement }] } },
  });

  return {
    participant: wrap({
      id: assignmentRef,
      host_reference: assignmentRef,
      kind: "participant",
      scopes: ["session:create", "session:write", "evidence:write"],
    }),
    reviewer: wrap({
      id: "assessment-review",
      kind: "reviewer",
      scopes: ["review:read", "review:annotate"],
    }),
    projection: wrap({
      id: "assessment-projection",
      kind: "service",
      scopes: ["projection:read"],
    }),
  };
}
```

The function returns a map for illustration; the issuer hook must select one
entry, for example `assessmentClaims(...).participant`, before adding its
`ext.proctoring` value to the access token.

Use Unix epoch seconds. For a disposable evaluation, set the recording
deadline to an hour after setup and retention to eight days after that
deadline. The toolkit requires the upload deadline to be exactly seven days
after the recording deadline. Scope a reviewer to one session by setting its
`session_id` to that UUID while keeping the matching `collection_id`. A
`null` reviewer session ID covers the authorized collection. For a read-only
reviewer, omit `review:annotate`. Send service tokens only to your backend.

If you use Hydra, you can deploy the optional
[entitlement-preparation service](../services/platform-entitlements/README.md).
It reads a normalized eligibility projection that your trusted platform
adapter maintains. Its private API supports the consent hook by preparing a
participant grant. Hydra must still sign the resulting access token.

## Launch and admit the participant

Link to `proctoring://launch` from your assessment page. If an access token
can contain several active participant grants, select the one for the current
assignment with
`proctoring://launch?entitlement_id=<url-encoded-entitlement-id>`. The link
selects a signed grant. The desktop authenticates through the system browser
and the server verifies the access token and eligibility grant during
admission.

Register the desktop as a public native OIDC client using Authorization Code
with PKCE S256, `openid`, no token endpoint client authentication, and the
exact redirect URI `proctoring://oauth/callback`. The desktop reads the
provider's discovery document and opens the system browser; see the
[desktop connection settings](../desktop/README.md#connect-to-your-deployment).

The desktop calls `POST /v1/sessions/admit` with the participant access token,
the entitlement ID, and a durable UUID `idempotency_key`. A custom client
should persist the UUID before its first attempt and reuse it for retries of
that admission. Successful retry returns the same session and credential.
Use the returned session credential as the bearer for participant state,
event, evidence, and manifest operations. Keep it in private client storage.
Use the [TypeScript](../sdks/typescript/README.md) or
[Python](../sdks/python/README.md) examples to integrate a custom API caller.

Capture and transfer can continue with the admitted credential during an
OIDC outage, subject to the session deadlines and revocation. For a change
to an existing session's authorization, use the revocation endpoint with a
trusted `session:revoke` grant. For future admissions, issue an updated claim
through fresh authorization.

## Project session state into your platform

Poll `GET /v1/changes` with a collection UUID and a backend access token
with `projection:read` for that collection. Start at cursor `0`. Pass
`page.next_cursor` from your last committed transaction as `after` on the
next request.

- On `session.admitted`, associate the emitted `session_id` with the
  assignment from `payload.host_reference`. Keep participant names and
  other personal details in your platform. If you omit the reference, persist
  the association in your trusted admission flow.
- Use a transaction to apply the page and save `next_cursor` together. Make
  event application idempotent by collection and event cursor. Advance to
  the page cursor even if your projection ignores some event types.
- Use `session.storage_completed` to track completed manifests. Keep storage,
  validation, and review status distinct in your UI.
- Use the HTTP feed to catch up after any interruption. The WebSocket feed is
  optional and requires an authenticated handshake. Resume with the same
  durable cursor after disconnects or duplicate delivery.

## Attach review to your application

Use a reviewer token for playback, coverage, and human annotations. The API
issues short-lived storage URLs after verifying the recording is submitted,
the reviewer is authorized, and each object is valid. Fetch fresh playback
pages when a signed URL expires. Fetch pages through your trusted application
backend or same-origin proxy and keep bearer credentials there. Pass the
authorized data to [React review](../sdks/react-review/README.md) to group
segments onto a timeline with coverage and human notes.

For on-demand live viewing, grant `live:publish` to the participant and
`live:view` to the reviewer only where policy allows, and follow the
[live-view lease protocol](live-view-leases.md) for viewer and publisher
lifecycles and source consent. Use [the recording verification steps](deploying.md#verify-a-recording)
for the baseline assessment flow.

The [OpenAPI document](openapi.yaml) defines the HTTP interface. Raw
application endpoints are under `/v1`. The desktop build takes a base
URL with `/v1`; the TypeScript and Python SDK constructors append it to
the origin they receive.
