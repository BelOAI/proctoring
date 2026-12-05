# Enable live viewing

Connect the server and clients to your LiveKit deployment before enabling this feature. The API authorizes the session and issues leases. The desktop publishes permitted tracks directly to LiveKit and the reviewer subscribes there.

## Allow a reviewer to view a session

1. Set the API runtime Secret's `LIVEKIT_URL`, `LIVEKIT_API_KEY`, and `LIVEKIT_API_SECRET`. Check the [LiveKit network paths](../operate/operate-and-recover.md#network-paths) from the API and both client networks.
2. Grant the participant `live:publish` and grant the assigned reviewer `live:view`. Limit publisher track sources in `live_media_policy`. Camera and audio require participant consent for the current session and policy version.
3. From the reviewer backend, call the viewer lease endpoint with a client-generated UUID. Use the returned short-lived token to subscribe in the assigned room. Renew the lease with a fresh host token before it expires. Reuse the same lease UUID when retrying acquisition.
4. Verify that an active, recording participant publishes only the allowed tracks. Release the viewer lease when the reviewer leaves. When the last viewer leaves, the server removes the publisher.

Viewer leases last up to five minutes. Publisher leases last up to 60 seconds. LiveKit JWTs last up to 30 seconds. Session, viewer, and token deadlines can shorten those limits. Use the [API reference](../reference/api.md) for renew and release operations.

## Require live viewing at admission

Set `live_media_policy.required` to `true` and include `live:publish` in the signed participant grant. The client must support enforcement and send `X-Proctoring-Live-Policy: 1` at admission. Deployment order matters. Roll out server support and compatible desktop builds before issuing required policies.

Verify a required session checks policy online before recording. If the live connection drops during capture, local recording continues and the desktop retries live publication. If a session is revoked during a LiveKit outage, the API records revocation and the worker retries participant removal after connectivity returns.
