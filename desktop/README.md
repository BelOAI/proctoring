# Proctoring desktop toolkit

## Connect to your deployment

Start with a healthy [Helm deployment](../docs/deploying.md#kubernetes-quickstart).
Register a **public native application** in your identity provider for
Authorization Code with PKCE S256, `openid` scope, token endpoint
authentication `none`, and the exact redirect URI
`proctoring://oauth/callback`. Configure the provider to issue a signed JWT
access token with the API audience and the participant entitlement. The app
opens the system browser and receives the callback through the installed
`proctoring` URL handler. [Issuer and claim setup](../docs/platform-integration.md)

| Build variable | Value |
| --- | --- |
| `PROCTORING_OIDC_ISSUER` | Your issuer URL, such as `https://id.example.com`. The app reads `<issuer>/.well-known/openid-configuration`. |
| `PROCTORING_OIDC_CLIENT_ID` | The public native client ID from the provider. |
| `PROCTORING_API_BASE` | The HTTPS API URL **including** `/v1`, such as `https://proctoring.example.com/v1`. |
| `PROCTORING_OIDC_AUDIENCE` | Optional `audience` authorization parameter for providers that accept it. The issued token must always contain the API's configured audience. |
| `OIDC_PROCTORING_CLAIM_PATH` | Optional dot-separated claim path. Use the same path as the server. The default is `ext.proctoring`. |

### Build and install

Build on the target OS using the source revision associated with the deployed
API, Node.js 22, Rust 1.90 or newer, and the target's native toolchain. On Linux,
install the GTK/WebKit, PipeWire, D-Bus, ALSA, and libav development packages
and the compiler versions used by the installer workflow. Run the app in a
desktop session with an available Secret Service keyring. On macOS, install
the Xcode command-line tools and run `rustup component add llvm-tools`. On
Windows, use the MSVC toolchain and WebView2. See the
[installer workflow](../.github/workflows/desktop-installers.yml) and
[Tauri prerequisites](https://v2.tauri.app/start/prerequisites/).

From the repository root on Ubuntu or macOS, set the connection variables
before building. Run the build command for your OS.

```sh
cd desktop
npm ci
export PROCTORING_OIDC_ISSUER=https://id.example.com
export PROCTORING_OIDC_CLIENT_ID=proctoring-desktop
export PROCTORING_API_BASE=https://proctoring.example.com/v1

# Ubuntu
npm run tauri build -- --bundles deb --config src-tauri/tauri.release-unsigned.conf.json

# macOS
npm run tauri build -- --bundles dmg --config src-tauri/tauri.release-unsigned.conf.json
```

On Windows, use PowerShell from the repository root.

```powershell
Set-Location desktop
npm ci
$env:PROCTORING_OIDC_ISSUER = "https://id.example.com"
$env:PROCTORING_OIDC_CLIENT_ID = "proctoring-desktop"
$env:PROCTORING_API_BASE = "https://proctoring.example.com/v1"
npm run tauri build -- --bundles nsis --config src-tauri/tauri.release-unsigned.conf.json
```

Install the bundle from the location printed by Tauri, typically under
`desktop/src-tauri/target/release/bundle/`. These unsigned evaluation builds
disable updater artifacts. Build again for another destination. The
[stock demo installers](../docs/demo-v0.1.0.md) ship without connection
settings.

### Record and submit

1. Open the installed app and select **Sign in**. A host page can also link to
   `proctoring://launch`, or use
   `proctoring://launch?entitlement_id=<url-encoded-entitlement-id>` to select
   one of several participant grants in the signed access token.
2. Complete sign-in in the browser and let it reopen the installed app.
   If admission is temporarily unavailable after sign-in, retry from the app
   to reuse the same pending admission. Credentials stay in the OS keyring.
3. Choose the permitted capture sources, grant the system permissions the
   app requests, and select **Start recording**. On Wayland, keep the
   selected display available to the ScreenCast portal. On macOS, confirm
   screen and audio permissions in System Settings when prompted.
4. Select **Stop recording**, then **Submit session**. Uploads continue while
   the recording runs and after it stops. If storage is unreachable, keep the
   local files and use **Retry uploads** after reconnecting. Wait for the
   server receipt before removing confirmed local files.
5. [Verify the submitted recording as a reviewer](../docs/deploying.md#verify-a-recording).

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

### Capture and recovery

Implemented: app shell, typed command boundary, durable SQLite WAL journal,
append-only event outbox, native atomic segment files and recovery metadata,
idempotent event synchronization, resumable direct/multipart upload primitives,
and explicit session manifest completion in the Rust client core.

Each finalized segment wakes background uploads while recording continues.
The session shows confirmed and pending bytes, measured transfer speed, and an
ETA for the current queue. Estimates exclude server confirmation time. When
the storage endpoint cannot be reached, pending evidence stays on disk and
retries on the durable schedule. **Retry uploads** makes the selected queue
eligible immediately. The desktop distinguishes direct storage failures from
failures of the Proctoring API.

**Submit session** queues a durable request that resumes after restart. The
client submits the manifest after the server confirms every segment. The
completed manifest and receipt then authorize the separate cleanup action.
`Save a local draft` does not imply recording or upload.
A local draft has no server authority. Session credentials are not stored in
SQLite and are not returned to the webview.

Creating a local draft writes the draft row and its `session.draft_created`
event in one SQLite transaction. Events use a contiguous durable cursor and
remain queued until the exact acknowledged sequence is recorded. Network calls
run outside the SQLite lock; the UI can request a retry after restart.

Linux capture emits provenance-bearing, model-free audio-level technical
events (activity, quiet, clipping, or unavailable) from bounded PCM windows.
This detector does not infer speech, speaker identity, or misconduct. An
optional Whisper.cpp transcription adapter exists. The desktop does not run
live transcription; the post-session analysis worker extracts bounded windows
from uploaded audio and persists transcript results. Runtime/model approval and
deployed transcription quality remain unqualified. Speech classification is
not connected to live capture. Windows, macOS, and Linux camera frames feed bounded
gaze sampling workers, and all three participant flows offer a session/display-
bound fullscreen 3×3 calibration; only fitted coefficients and a calibration
ID are retained in the OS credential store. Raw frames and features remain
inside native/Rust workers. Missing helpers or models keep the flow explicitly
unavailable. macOS Rust integration compiles on the host and its Swift package
tests pass; Linux and Windows native targets compile in CI, while packaged clients,
device/display mapping, and gaze accuracy remain unqualified. Linux Wayland,
macOS ScreenCaptureKit, and Windows Graphics Capture have lease-gated display
publishers. Each also has opt-in bounded microphone, selected-camera, and
selected-system-audio publication paths. Every optional source requires host
policy and participant consent for the exact session; camera and system audio
are tapped only from sources already selected for recording. macOS system audio
comes from the lowest selected ScreenCaptureKit display stream and includes the
proctoring process's audio; Linux requires an exposed monitor source. Source
checks pass on available targets, while packaged media, physical-device
behavior, and publish/subscribe remain unqualified. The analysis crate has a
pluggable native OCR interface and optional Tesseract backend; Linux Wayland submits bounded
display samples to its worker, but runtime/model data are not packaged. macOS
capture queues finalized native MP4 segments and explicit
coverage/failure events into the local journal. The macOS input monitor also
persists count-only activity windows or explicit unavailable intervals. Its durable startup marker
is paired with atomic per-segment metadata sidecars. A recovery sidecar is
fsynced before each AVAssetWriter segment starts; matching interrupted MP4s are
preserved and recorded as unavailable coverage, and recording resumes only if
the original session timeline remains valid. A valid marker written before
MP4 creation records a 1 ms unavailable point and advances its source index;
checkpoint temps reconcile only against a trusted stable identity. Startup imports validated
MP4/metadata pairs; orphaned and malformed artifacts remain preserved and block
completion. Linux pending encoder artifacts with a valid recovery marker are
also preserved, recorded as interrupted/unavailable coverage, and no longer
block a later recording. Stopping capture closes its final segments and leaves
the upload queue running. A subsequent submission persists the server receipt
in the local journal.

| Desktop target | Current state |
| --- | --- |
| Windows 10/11 x64 | WGC/WASAPI and WinRT camera sources feed bounded Media Foundation H.264/AAC segment encoders and the local journal; staged-media recovery is implemented but signed package and device qualification remain |
| macOS 13+ Intel and Apple Silicon | ScreenCaptureKit/AVFoundation capture and AVAssetWriter segments are wired through Swift C ABI into the Rust journal; signed package, physical-device, sleep/resume and recovery qualification remain |
| Linux x64, glibc 2.35+, X11/Wayland | Wayland portal/PipeWire display, camera, and audio capture and X11 RandR display capture are wired to bounded native queues and the recorder; finalized MP4/marker pairs reconcile after restart, while incomplete or ambiguous staging is preserved and blocks recording; Linux device qualification, FFmpeg packaging/license review, and signed package qualification remain |

Linux CI compiles the native capture crate and Tauri shell on Ubuntu 22.04,
whose glibc 2.35 matches the declared minimum, and also checks Ubuntu 24.04.
This is compile coverage; it does not qualify packaged capture or recovery.

Installed virtual-source checks and physical-device qualification are tracked
in the [qualification matrix](../docs/qualification.md). Four-display behavior,
camera/display/microphone/system-audio synchronization, sleep/resume, packaged
LiveKit publish/subscribe, and safe restart reconciliation remain qualification work.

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
