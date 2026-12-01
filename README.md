# Proctoring Toolkit

Independent proctoring server and desktop toolkit. The server owns admitted
session state and evidence metadata; the client retains a durable local journal
and uploads finalized evidence directly to an S3-compatible object store.

## Repository layout

- `crates/contracts`: versioned API types shared across toolkit components.
- `crates/client-core`: durable SQLite WAL session/outbox journal.
- `services/server`: standalone Rust HTTP service with direct-to-object-store upload negotiation.
- `services/platform-entitlements`: trusted Platform/Hydra entitlement-preparation reference API with a separate eligibility/season-retention projection.
- `services/platform-entitlements`: trusted Hydra-only reference API that resolves normalized eligibility records and derives upload deadlines.
- `services/analysis-worker`: post-session, bounded transcription worker using authorized playback and transcript APIs.
- `desktop`: Tauri/React shell and Rust local engine.
- `docs/openapi.yaml`: canonical HTTP contract.
- `sdks`: TypeScript/Python SDKs and reusable React review components.
- `deploy/chart`: independent Helm deployment.
- `docs/releasing.md`: immutable package, image, chart, and desktop release flow.

## Development

Install Rust 1.85 or newer for the root Rust workspace and Rust 1.90 or newer
for the Tauri desktop shell. Run `cargo check --workspace` for the server and
shared Rust crates. The server needs
`DATABASE_URL`, `OIDC_ISSUER`, `OIDC_AUDIENCE`, `OIDC_JWKS_URL`,
`OIDC_PROCTORING_CLAIM_PATH` (default `ext.proctoring`), `S3_ENDPOINT`,
`S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY`, `S3_BUCKET`, `LIVEKIT_URL`,
`LIVEKIT_API_KEY`, `LIVEKIT_API_SECRET`, and a random
`SESSION_CREDENTIAL_PEPPER` of at least 32 bytes. It applies checked-in SQLx
migrations at startup. The API validates configured host JWT entitlements and
admits sessions with scoped credentials. Evidence is uploaded directly to
configured S3-compatible storage; the API stores metadata and verifies object
checksums. A final manifest closes capture/storage with an exact object set and
explicit coverage ranges. Media validation and review remain separate pending
states. Reviewers with scoped entitlements can request short-lived direct URLs
for verified segments, and the React package groups those segments on a shared
timeline. Receipt fields distinguish provider-verified single-PUT SHA-256 from
multipart part-MD5/ETag confirmation; multipart whole-object SHA-256 remains a
client declaration. See [evidence integrity](docs/evidence-integrity.md). A
database-claimed retention worker removes object keys at each
session's deadline while retaining receipt metadata. The API supports
resumable multipart transfer and durable LiveKit viewing leases, and the Tauri
shell uses the durable local segment journal. Client-core contains a bounded
direct/multipart upload coordinator with idempotent event replay and ACK; the
Tauri shell performs PKCE admission, stores session credentials in the OS
keyring, and retries uploads in the background without sealing sessions.
The three native recording paths close independent [fMP4 objects](docs/fmp4-v1.md)
and wake two background upload slots while capture continues. Linux uses
libav in-process with Wayland/PipeWire and X11/RandR capture. Linux camera
capture uses a separate portal-authorized PipeWire source. Interrupted encoder
artifacts that cannot be safely recovered remain on the device, with explicit
unavailable coverage. Linux Wayland,
macOS, and Windows have lease-gated LiveKit display publishing with separately
consented, bounded camera, microphone, and system-audio tracks. Camera and
system-audio publication uses only sources selected for the active recording;
all optional tracks require host policy and session-bound consent. Packaged and
deployed qualification remains outstanding. Windows
records bounded H.264/AAC segments into the same journal, with staged-media restart recovery
that preserves ambiguous evidence and only cleans confirmed media after the
completed server manifest and matching upload receipt are present.
`complete_session` explicitly submits the final event cursor and immutable
manifest after upload, then permits local cleanup only after its durable
receipt. Full capture parity across the OS matrix, qualified face/gaze/speech
analysis, approved transcription runtime/model quality, packaged qualification of live
viewing on Linux, macOS, and Windows, provider-version purge qualification,
production capacity, and deployed outage behavior remain outstanding. The
standalone Platform entitlement API is implemented as a reference service, but
BeloAI still must project its eligibility, consent, and season-retention state
into that service and wire it into Hydra; this repository neither reads nor
changes the legacy platform. A scoped audit endpoint records
write-side outbox changes and review access. Do not use it for production
evidence until the qualification gates are satisfied.

## Integration boundary

BeloAI authenticates participants and reviewers and supplies a signed,
versioned entitlement in its OIDC access token. The toolkit validates the JWT
locally and exchanges an entitlement for scoped session credentials. The server
does not depend on BeloAI databases, Keto, Kratos, NATS, or its Python packages.

The new API intentionally does not import legacy state or accept legacy
contracts. Historical evidence remains in the existing private archive.

OIDC entitlement shape and claim guidance: [docs/oidc-claims.md](docs/oidc-claims.md).
Deployment configuration: [docs/deploying.md](docs/deploying.md).

System boundaries: [docs/architecture.md](docs/architecture.md). BeloAI
integration: [docs/beloai-integration.md](docs/beloai-integration.md). Migration
and cutover: [docs/migration-runbook.md](docs/migration-runbook.md). Qualification
gates: [docs/qualification.md](docs/qualification.md).

Release process: [docs/releasing.md](docs/releasing.md).
