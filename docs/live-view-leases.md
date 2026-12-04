# Live-view leases

Live viewing is wired into the server in `services/server/src/main.rs` and the
lease/token service lives in `services/server/src/live_view.rs`. The API is
mounted under `/v1`. It uses the independent LiveKit deployment configured by
`LIVEKIT_URL`, `LIVEKIT_API_KEY`, and `LIVEKIT_API_SECRET`; it does not route
media through the Proctoring API or object storage.

## HTTP API

All grant responses use `LiveLeaseGrant`:

```json
{
  "lease_id": "uuid",
  "session_id": "uuid",
  "role": "viewer",
  "room": "proctoring-<session uuid without hyphens>",
  "participant_identity": "viewer-<lease uuid without hyphens>",
  "livekit_url": "wss://live.example",
  "token": "short-lived LiveKit JWT",
  "expires_at": 1730000000,
  "token_expires_at": 1729999730
}
```

| Route | Authorization | Request | Result |
| --- | --- | --- | --- |
| `POST /v1/sessions/{session_id}/live-view/leases` | Host access token with reviewer `live:view` entitlement for this session or its collection | `{ "lease_id": "<client-generated UUID>" }` | Viewer grant; retry with the same lease ID |
| `POST /v1/sessions/{session_id}/live-view/leases/{lease_id}/renew` | Fresh host access token with the same entitlement | No body | Renewed viewer grant |
| `DELETE /v1/sessions/{session_id}/live-view/leases/{lease_id}` | Host access token with reviewer `live:view` entitlement; the ID must be a viewer lease for this session | No body | `204 No Content` |
| `POST /v1/sessions/{session_id}/live-view/publisher` | Admitted participant session credential with `live:publish` | `{ "lease_id": "<client-generated UUID>" }` | Publisher grant; retry with the same lease ID |
| `POST /v1/sessions/{session_id}/live-view/publisher/{lease_id}/renew` | Owning participant's session credential with `live:publish` | No body | Renewed publisher grant |
| `DELETE /v1/sessions/{session_id}/live-view/publisher/{lease_id}` | Owning participant's session credential with `live:publish`; the ID must be a publisher lease for this session | No body | `204 No Content`; removes the publisher from LiveKit |

Viewer authorization comes from the validated host token's version 1
`ext.proctoring.entitlements`. The matching entitlement must have
`kind: "reviewer"`, include `live:view`, and identify either this session or
its collection. The server derives the collection binding from the session
row. Publisher authorization comes from the admitted session credential and
the server's immutable participant subject; request data cannot select another
session owner.

The session must be `recording` or `uploading`, and both recording and
retention deadlines must be in the future. The server permits up to 50 active
viewer leases per session. Viewer leases last at most five minutes and are
capped by the validated host token expiry and recording deadline. Publisher
leases last at most 60 seconds and are further capped by the latest active
viewer lease and recording deadline. LiveKit JWTs last at most 30 seconds.
Renew a viewer lease with a newly authorized host token; renew a publisher
lease with the participant credential. Both should be renewed before their
lease expiry.

Viewer JWTs may subscribe in the session room but cannot publish or send data.
Publisher JWTs may publish only the track sources listed in publish_sources.
The participant desktop allows live viewing by default when starting a recording
and shows the permitted sources on the setup screen.
Creating an authorized viewer lease is the proctor’s request. The recorder
checks for active requests with `GET /v1/sessions/{session_id}/live-view/publisher`
using the participant credential. No media leaves the recorder until the server
confirms an active viewer, the participant’s choice is enabled, and a publisher
grant has been issued. Each permitted recorded display, camera, microphone, and
system audio input is published as an independent track.

Default admission allows all four media categories. An explicit host allowlist
still applies, and camera and audio require session- and policy-version-bound
consent before publication. Viewer JWTs cannot publish and publisher JWTs cannot
subscribe or send data. Treat the returned `token` as a secret. System audio
uses LiveKit’s `screen_share_audio` source and follows the recording’s audio
settings.

### Sessions that require live viewing

The entitlement issuer can set `live_media_policy.required` to `true` in the
signed participant entitlement. The entitlement must include `live:publish`.
Admission stores the policy and returns it from
`GET /v1/sessions/{session_id}/capabilities`. Policies without the field,
including previously admitted sessions, are voluntary.

A client that enforces mandatory policies sends `X-Proctoring-Live-Policy: 1` at
admission. Mandatory admissions without that header receive HTTP 426 with
`client_update_required`. Deploy server support and distribute compatible
participant clients before issuing mandatory entitlements. SDK callers can opt
in through `supportsRequiredLiveViewing` in TypeScript or
`supports_required_live_viewing` in Python once their client implements the
mandatory behavior.

The desktop checks policy with its admitted credential before starting capture.
An updated policy must be displayed and accepted with a new start action.
Mandatory sessions require an online check at start. Voluntary sessions can
start offline with verified rules cached for that session. If the connection
drops during recording, local capture continues and the desktop retries live
viewing automatically.

The TypeScript and Python SDKs expose viewer acquire/renew/release and
publisher acquire/renew/release methods. `docs/openapi.yaml` defines the request,
response, authorization, and error contracts.

## Revocation and reconciliation

`POST /v1/sessions/{session_id}/revoke` commits the session's revoked state and
outbox event first, then calls `LiveViewService::revoke_session`. The service
marks outstanding leases revoked and removes their participants from LiveKit.
If LiveKit removal fails, the route logs the deferred failure; the lease rows
remain pending removal for the worker.

The `live_view_worker` runs every five seconds and calls
`terminate_inactive_publishers(100)`. The bounded scan retries removal for
revoked or expired leases, sessions that are no longer recording/uploading,
sessions past their recording deadline, and publishers without active viewers.
Releases remove the viewer immediately and also terminate the publisher when
the final viewer leaves. LiveKit participant removal uses a 16-slot semaphore,
a two-second acquisition deadline, and a three-second HTTP timeout. Removal
of an already absent room or participant is treated as complete.

## Persistence and operational limits

Migration `0010_live_view_leases.sql` stores lease IDs, session/role bindings,
participant identities, expiry, revocation, and removal state. Migration
`0016_live_view_removal_retry.sql` adds multi-worker claims and bounded retry
backoff for participant removals. PostgreSQL is authoritative; LiveKit JWTs are
short-lived derivatives. An admitted participant uses the toolkit session
credential for publisher operations.

The Tauri client manages publisher grants in Rust. Capture feeds are enabled
only for the current recording and its publisher grant. While the server
reports an active proctor request, the participant cannot disable live sharing.
The client rechecks this requirement before applying a disable command.
Participants in voluntary sessions can turn off automatic live viewing after
the request ends. In mandatory sessions automatic live viewing stays enabled
throughout capture, including between requests. Ending capture, losing the
final viewer, and revoking the lease end
media delivery. The server’s lease expiry and
reconciliation worker cover client crashes.

The consent and source-grant API and native microphone/display paths are
implemented; Linux CI, macOS Swift tests, and native target compilation provide
source-level coverage. Packaged capture, physical-device behavior, LiveKit
deployment and shared Redis for multi-node LiveKit, end-to-end publish/subscribe
and removal, failure-retry behavior against a deployed server, and
qualification with 50 concurrently viewed sessions remain unverified. The
50-viewer cap is a guardrail, not a measured capacity claim.
