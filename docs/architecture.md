# Toolkit architecture

The toolkit is independently deployable and has no runtime dependency on
BeloAI services. BeloAI remains the identity and policy authority; the toolkit
is the authority for an admitted recording's lifecycle and evidence metadata.

## Service boundaries

These are target ownership boundaries; they are not a claim that every listed
capability is implemented. See `migration-baseline.md` for the current parity
matrix.

| Component | Owns | Must not own |
| --- | --- | --- |
| BeloAI integration | Eligibility, contest rules, OIDC, participant/reviewer pages, branded installers | Recording evidence, toolkit session state |
| Desktop toolkit | Capture orchestration, local recovery journal, analysis provenance, transfer queue | Eligibility decisions or final adjudication |
| Proctoring API | Implemented: admission, immutable subject/session binding, lifecycle, event sequence, upload receipts, short-lived reviewer playback URLs, retention status/purge and scoped audit reads | Raw media proxying or olympiad policy |
| PostgreSQL | Session metadata, idempotency keys, event/outbox cursors, revocations, retention state and append-only audit events | Media blobs |
| S3-compatible storage | Finalized media segments and derived artifacts | Authorization decisions |
| LiveKit | Ephemeral real-time media while an authorized viewing lease exists; server-side lease/token APIs are implemented | Recording archive or durable session state |
| Review package | Segment-aware synchronized playback, zoomable multitrack timeline, source and transcript seeking, human annotations, and separate automated findings/technical events | Participant identity, contest navigation or adjudication |

## Admission and independent operation

1. The desktop shell obtains an access token through the host's external
   browser Authorization Code + PKCE flow. BeloAI supplies issuer, client ID,
   API URL and entitlement request in its branded build.
2. The API validates issuer, audience, signing algorithm and JWKS signature,
   then validates the versioned `ext.proctoring` entitlement.
3. Admission binds the authenticated subject to the server-selected recording
   reference and policy deadlines. Client-supplied references are not authority.
4. The API returns scoped session credentials. Once admitted, lifecycle and
   upload operations use these credentials until the signed upload deadline,
   even if the OIDC provider or BeloAI is temporarily unavailable.
5. Client-core writes finalized evidence locally, records explicit coverage,
   and uploads directly to object storage using short-lived scoped URLs. Its
   bounded coordinator is connected to Tauri background sync. macOS, Linux
   Wayland, and Windows have local segment-writer paths; Linux requires an
   externally supplied FFmpeg runtime; Windows validates and reconciles staged
   media but still needs native crash qualification. The API receives metadata
   and checksums, not media.
6. The API emits durable change records in a PostgreSQL outbox. Host services
   commit each collection cursor with their local projection. A bounded
   WebSocket endpoint polls that outbox and sends best-effort change pages;
   consumers resume through `/changes` after reconnect and must tolerate
   duplicate delivery.
   The `review.annotation.created` event carries both `at_ms` and optional
   `ended_at_ms`, so host projections preserve whether a human note is a point
   or an interval annotation.

## Data and recovery rules

- The Tauri shell uses the client-core SQLite WAL journal. It migrates existing
  local drafts and queued events, and the core persists finalized media files,
  recording/upload deadlines, coverage, upload attempts and receipts. Tauri
  admission uses PKCE/keyring state; background sync runs in a blocking worker.
- The `proctoring_client_core::upload::upload_pending` API is synchronous and
  runs network work on up to two scoped worker threads. Tauri invokes it from a
  blocking worker and releases the SQLite lock during network calls. All media
  transfer entry points share one FIFO two-slot limiter, and the journal only
  claims the batch about to be dispatched so waiting work remains retryable.
  A slot is released between network attempts while exponential retry backoff
  is persisted in the journal.
- Admission requires a caller-persisted idempotency key. A retry returns the
  same session ID and credential; reuse for a different entitlement is
  rejected. Server event sequences are monotonic within a session.
- Outbox cursors are allocated transactionally per collection, so a concurrent
  transaction cannot commit a lower cursor after a consumer advances past it.
  Host projections store a separate cursor for each collection.
- Capture status, transfer confirmation, media validation and review status
  are distinct dimensions. `uploaded` never means `playable` or `complete`.
- A bounded server worker claims verified objects only after manifest
  completion, probes the MP4 container and expected audio/video stream, and
  records `valid`, `invalid`, or `unavailable` results through the outbox. The
  probe does not establish full decodability or capture completeness; see
  [media validation](media-validation.md).
- The macOS capture runtime stops at the admitted recording deadline and
  journals finalized segments and explicit coverage/failure events. Atomic
  per-segment metadata sidecars support restart reconciliation; orphaned or
  malformed artifacts stay preserved and block completion. An explicit
  admitted-session action uploads remaining evidence, completes the server
  manifest, stores the receipt, and only then cleans local media. Capture stop
  alone does not complete the manifest.
- The Linux Wayland runtime records portal-selected displays and selected audio
  segments using an external FFmpeg runtime; X11 uses a RandR monitor backend
  through the same recorder. Wayland reconciles finalized staging pairs after
  restart and records bounded audio-level events with provenance. Linux camera
  nodes are selected from the XDG camera portal's scoped PipeWire remote and
  recorded as a separate `camera:primary` source. Windows produces bounded H.264/AAC
  segments and explicit coverage events; restart recovery validates staged
  metadata and media, reconciles safe finalizations, and preserves ambiguous
  artifacts. Both paths still need native crash and packaged qualification.
- The server's retention worker removes object keys at the authoritative
  retention deadline and preserves the database manifest/receipt tombstone.
  Client-core cleanup requires matching server receipts and a completed
  manifest. The Tauri client has an explicit completion action that runs the
  upload, exact-manifest receipt, and cleanup sequence.
- Revocation rejects subsequent session operations and requests LiveKit
  participant removal for active viewing leases. A five-second lease reaper
  retries failed removals. Previously issued playback URLs can remain usable
  until their short expiry.
- Recording objects are purged at their parent retention deadline. The audit
  API is scoped by `audit:read`; derived artifacts and provider-version purge
  behavior remain unqualified. Logs do not contain media URLs, tokens, or
  recording bytes.

## Load and failure controls

Bound database pool waits, per-subject admission, API request bodies, active
upload negotiation, event batches, outbox delivery and live lease startup.
Every wait has a deadline and overload returns a retryable response with a
retry hint where safe. Control-plane saturation must not block local capture.
Qualify PostgreSQL, R2/S3 and LiveKit independently; the configured session
count is not a capacity claim until measured under realistic event and media
cadence.

## Deployment separation

The OCI image and chart deploy only the control plane. PostgreSQL, object
storage, OIDC/JWKS, and LiveKit are externally configured services. Each
environment has a separate database, signing/pepper secrets, storage namespace
and LiveKit credentials. BeloAI pins an exact chart version and image digest;
toolkit release publication never deploys production by itself.

