# Proctoring desktop toolkit

The desktop toolkit is a participant application for signing in, recording
permitted sources, and submitting evidence to a configured Proctoring API.
Start with the [desktop setup and participant journey](../docs/desktop.md) for
organizer configuration, build and install steps, OS permissions, and recovery.
For reviewer playback and annotations, see the [review journey](../docs/review.md).

This repository's generic evaluation installers are unsigned and built without
an organizer's OIDC/API settings. A host must configure those values in its
trusted build environment; the installed app does not offer a runtime server
configuration screen. Published installer formats and release qualification
are described in [release documentation](../docs/releases.md).

## Connect to your deployment

Follow the [deployment setup](../docs/desktop.md#prepare-the-deployment-and-identity-provider)
to register the public OIDC client and set the trusted build configuration.

### Build and install

See [OS prerequisites and build commands](../docs/desktop.md#build-and-install).

## Desktop internals

The Tauri v2 and React desktop app records and submits evidence. The Rust
process owns local state; the webview communicates through typed Tauri
commands in `src/engine.ts`. Local metadata and the event outbox use SQLite
WAL in the OS application data directory. macOS has a connected native
capture-to-journal path. The macOS segment delegate writes CMAF fragments.
Linux uses in-process libav with Wayland/PipeWire and X11/RandR capture.
Windows uses a fragmented Media Foundation sink with its WGC/WASAPI inputs.
Each source produces standalone fMP4 objects. Finalization validates the
media structure before the file enters the durable local queue. Native package and crash qualification
remain outstanding.

## Development

With the same build prerequisites and connection environment, run from this
directory:

```sh
npm ci
npm run tauri dev
```

The [installer workflow](../.github/workflows/desktop-installers.yml) builds
unsigned installers for CI and qualification. Use your own signing and
notarization credentials when distributing production installers.

Updater checks are manual and require an explicit user action. Update endpoints
and the public verification key are injected into a generated Tauri config by
`npm run build:tauri -- staging` or `npm run build:tauri -- stable`; the script
requires a matching channel endpoint template, public key, and
`TAURI_SIGNING_PRIVATE_KEY`. Set `PROCTORING_UPDATE_ENDPOINT_TEMPLATE` to an
HTTPS URL containing `{channel}`, `{{target}}`, `{{arch}}`, and
`{{current_version}}`, and configure the matching
`PROCTORING_UPDATER_PUBLIC_KEY`. The two channels share a verification key
and embed distinct endpoints. Install the artifact built for the intended
channel. The script keeps signing secrets in the build environment.
Store the private key and optional `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` in the
trusted build environment. The installed app cannot select an endpoint or
change channel from the webview. The deployment operator supplies the
configuration, signs installers, and publishes the update manifest.

## Native engine boundary

Platform adapters implement `CaptureBackend` in `src-tauri/src/capture.rs`.
Capture and inference work must remain off the UI and async-runtime threads,
use bounded queues, share a monotonic session clock, and emit explicit
`CoverageEvent`s for interruptions, recoveries, unavailable sources, and
topology changes. A completed file or upload is not evidence of complete
capture coverage.
