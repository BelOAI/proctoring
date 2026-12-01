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
Current Linux, macOS, and Windows desktop paths publish `screen_share` and can
optionally add `microphone`, `camera`, and `system_audio` after host-policy
validation and participant consent for the exact session. Camera and audio taps
read only sources selected by the active recording. System audio maps to the
LiveKit `screen_share_audio` track source. Publishers cannot subscribe or
publish data. A publisher
lease cannot be acquired or renewed without an active viewer. Lease IDs are
stable idempotency keys and cannot be reused across sessions or roles. Treat
the returned `token` as a secret; do not persist or log it.

System-audio routing follows the capture backend: Windows uses the selected
WASAPI loopback source, Linux requires the already-selected PipeWire/PulseAudio
monitor source, and macOS uses the ScreenCaptureKit stream for the lowest
selected display. The macOS mix currently includes audio produced by the
proctoring process. These source paths are implemented but still require
physical-device and packaged-client qualification.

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
short-lived derivatives. The service does not depend on BeloAI during
admitted-session operation.

The Tauri client manages acquire/renew/release in Rust and never sends
publisher JWTs through webview IPC. Linux Wayland, macOS ScreenCaptureKit, and
Windows Graphics Capture publish display video from independent bounded taps.
Each platform also has an opt-in microphone path that copies only the
recording's selected microphone into a bounded nonblocking queue. The
participant checkbox records session- and policy-version-bound server consent
before the publisher lease is requested. A display-only start revokes previous
microphone consent. The LiveKit JWT source allowlist must exactly match the
requested source set. System audio and camera are not published by these paths.
All publishers require that same session's recording to be active, renew the
server lease and LiveKit token every 15 seconds, and stop on explicit stop,
capture feed closure, grant deadline, revocation, or loss of all viewers.
Process-crash cleanup relies on the server's 60-second publisher lease and
reconciliation worker.

The consent and source-grant API and native microphone/display paths are
implemented; Linux CI, macOS Swift tests, and native target compilation provide
source-level coverage. Packaged capture, physical-device behavior, LiveKit
deployment and shared Redis for multi-node LiveKit, end-to-end publish/subscribe
and removal, failure-retry behavior against a deployed server, and
qualification with 50 concurrently viewed sessions remain unverified. The
50-viewer cap is a guardrail, not a measured capacity claim.
