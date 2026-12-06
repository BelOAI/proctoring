# Live-view qualification harness

This standalone Rust tool exercises reviewer lease acquisition, real LiveKit
viewer joins, decoded video-frame delivery, viewer lease renewal, reconnects
with the renewed short-lived LiveKit token, and lease release. It pins the same
LiveKit Rust SDK version as the desktop client (`0.12.1`) and does not add a
dependency to the desktop package or the main Rust workspace.

The tool accepts one distinct synthetic or authorized review session ID per
viewer and is capped at 50 viewers. It fails a viewer if no video track or no
decoded video frame arrives. The report separates lease API, LiveKit connect,
first-track, first-frame, renewal API, reconnect, and release latencies. Session
and lease references in reports are truncated SHA-256 hashes; JWTs are never
printed or included in reports.

## Credentials and target guard

Provide the reviewer JWT through exactly one of these sources:

- `PROCTORING_REVIEWER_JWT` for a short local run.
- `PROCTORING_REVIEWER_JWT_FILE` for a file-backed token. The file is reread
  before each API call so an operator can atomically replace it with a fresh
  reviewer token during a long run.

The token is never accepted as a command-line argument. The HTTP client disables
redirects and proxies. The API target must be either loopback HTTP(S), or HTTPS
with an exact `--allow-api-host`. The LiveKit URL returned in each grant must be
loopback WS(S), or WSS with an exact `--allow-livekit-host`. The server-provided
LiveKit endpoint is validated before the SDK connects.

## Run

Build the independent harness:

```sh
cargo build --locked --manifest-path tools/live-view-qualifier/Cargo.toml
```

Loopback example (session IDs here are placeholders):

```sh
PROCTORING_REVIEWER_JWT_FILE=/secure/path/reviewer.jwt \
  cargo run --locked --manifest-path tools/live-view-qualifier/Cargo.toml -- \
  --api-base-url http://127.0.0.1:8080 \
  --allow-loopback \
  --viewers 2 \
  --duration-seconds 120 \
  --renew-every-seconds 15 \
  --session-id 00000000-0000-4000-8000-000000000001 \
  --session-id 00000000-0000-4000-8000-000000000002
```

Staging mode requires separate exact host allowlists for the API and LiveKit:

```sh
PROCTORING_REVIEWER_JWT_FILE=/secure/path/reviewer.jwt \
  cargo run --locked --manifest-path tools/live-view-qualifier/Cargo.toml -- \
  --api-base-url https://proctoring.staging.example \
  --allow-staging \
  --allow-api-host proctoring.staging.example \
  --allow-livekit-host livekit.staging.example \
  --viewers 50 \
  --duration-seconds 7200 \
  --renew-every-seconds 15 \
  --session-id '<authorized-session-uuid-1>' \
  --session-id '<authorized-session-uuid-2>'
```

Pass one distinct `--session-id` per viewer. The reviewer JWT must authorize
each session (or a common collection) and stay valid through the run. For a
multi-hour run, use the file source and replace it with a newly authorized JWT
before the current token expires. Renewal requests are measured separately
from LiveKit reconnects; each reconnect must receive a decoded video frame.
The run duration must exceed the renewal interval so at least one renewal is
observed.

## Interpretation

The observation window begins after every requested viewer decodes a first
frame. The report's `common_window_started_unix_ms` and
`requested_duration_seconds` identify that shared window for comparison with
recording and publisher evidence. Exit status 0 requires all viewers to
complete the window, renew and reconnect as scheduled, and confirm lease
release. Exit status 1 records observed failures and unconfirmed cleanup.
Exit status 2 indicates invalid arguments, credentials, or setup.

Every report sets `qualification_claimed` to `false`. This harness measures
viewer/API behavior and decoded video delivery only. It does not establish
1,500-session capacity, archive/media throughput, provider capacity, database
failover, or production qualification. Keep the full report with the server,
chart, LiveKit deployment, and infrastructure versions when a controlled run is
performed.
