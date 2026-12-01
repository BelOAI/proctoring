# Proctoring desktop toolkit

This is the initial Tauri v2 and React shell for the replacement client. The
Rust process owns local state; the webview communicates through typed Tauri
commands in `src/engine.ts`. Local metadata and the event outbox use SQLite
WAL in the OS application data directory. macOS has a connected native
capture-to-journal path. The macOS segment delegate writes CMAF fragments.
Linux uses in-process libav with Wayland/PipeWire and X11/RandR capture.
Windows uses a fragmented Media Foundation sink with its WGC/WASAPI inputs.
Each source produces standalone fMP4 objects. Finalization validates the
media structure before the file enters the durable local queue. Native package and crash qualification
remain outstanding.

## Current maturity

Implemented: app shell, typed command boundary, durable SQLite WAL journal,
append-only event outbox, native atomic segment files and recovery metadata,
idempotent event synchronization, resumable direct/multipart upload primitives,
and explicit session manifest completion in the Rust client core.

`desktop_status` reports server integration readiness separately from capture
readiness. A host-branded build may set `PROCTORING_OIDC_ISSUER`,
`PROCTORING_OIDC_CLIENT_ID`, and `PROCTORING_API_BASE` at compile time. The
BeloAI tour ID is supplied by the eligible host page or entered in the launch
context field. BeloAI can launch the app with
`proctoring://launch?tour_id=<uuid>`; the Rust engine forwards the selector as a Hydra authorization hint,
selects the matching participant entitlement from the returned access token,
and leaves all authority checks to the proctoring API. It performs
external-browser Authorization Code with PKCE, validates the OIDC issuer and
callback state, and admits the selected signed entitlement. It keeps
access/session credentials out of Tauri IPC and persists the pending PKCE
transaction, admission idempotency key, and admitted session credential in the
OS credential store. Register `proctoring://oauth/callback` with the host OIDC
client. The deep-link and keyring path has not yet been qualified on packaged
Windows, macOS, and Linux clients.

The UI provides browser sign-in for configured builds and shows admitted
sessions. Finalizing a segment wakes background uploads immediately. A
three-second fallback poll catches reconnects and scheduled retries. Two
application-wide transfer slots share the SQLite queue, rotating among ready
sessions and sources. Retry times are durable and a failed transfer releases
its slot. Event acknowledgements run separately. Manual sync and completion
share the transfer limit. Pending media and event acknowledgements survive
restart. A
server receipt and completed manifest are still required before local cleanup.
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
block a later recording. The admitted-session action uploads pending
evidence, completes the server manifest, persists its receipt and cleans local
files only after server confirmation. Manual capture stop alone does not claim
upload completion.

| Target in the replacement plan | Current state |
| --- | --- |
| Windows 10/11 x64 | WGC/WASAPI and WinRT camera sources feed bounded Media Foundation H.264/AAC segment encoders and the local journal; staged-media recovery is implemented but signed package and device qualification remain |
| macOS 13+ Intel and Apple Silicon | ScreenCaptureKit/AVFoundation capture and AVAssetWriter segments are wired through Swift C ABI into the Rust journal; signed package, physical-device, sleep/resume and recovery qualification remain |
| Linux x64, glibc 2.35+, X11/Wayland | Wayland portal/PipeWire display, camera, and audio capture and X11 RandR display capture are wired to bounded native queues and the recorder; finalized MP4/marker pairs reconcile after restart, while incomplete or ambiguous staging is preserved and blocks recording; Linux device qualification, FFmpeg packaging/license review, and signed package qualification remain |

Linux CI compiles the native capture crate and Tauri shell on Ubuntu 22.04,
whose glibc 2.35 matches the declared minimum, and also checks Ubuntu 24.04.
This is compile coverage; it does not qualify packaged capture or recovery.

No packaged platform has passed capture or recovery qualification. The macOS
path is implemented but not physically qualified. Four-display behavior,
camera/display/microphone/system-audio synchronization, sleep/resume, packaged
LiveKit publish/subscribe, and safe restart reconciliation remain qualification work.

## Development

Install Node.js and Rust 1.90 or newer, plus the platform prerequisites from
the Tauri v2 documentation, then run from this directory:

```sh
npm install
npm run tauri dev
```

Package with `npm run tauri build` on each target OS. Tauri installers are new
installers; they are not compatible with the legacy Electron updater channel.
The `desktop` CI matrix also builds unsigned qualification installers on each
OS runner: `.deb` on Ubuntu 22.04 and 24.04, `.dmg` on Intel and Apple Silicon
macOS, and NSIS setup `.exe` on Windows. CI creates a disposable updater key
under the runner's temporary directory and merges its public key plus an
`updates.invalid` endpoint through a temporary Tauri config. It deletes the key
after the build and uploads only the installer package as a named artifact for
five days. CI uses no production signing secrets; these packages are not
code-signed/notarized production installers, their updater signatures cannot
verify against production keys, and CI does not publish or deploy them.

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
change channel from the webview. BeloAI supplies branded configuration and
signs/promotes stable artifacts through its release wrapper; toolkit source
releases still do not publish installers or production update manifests.

## Native engine boundary

Platform adapters implement `CaptureBackend` in `src-tauri/src/capture.rs`.
Capture and inference work must remain off the UI and async-runtime threads,
use bounded queues, share a monotonic session clock, and emit explicit
`CoverageEvent`s for interruptions, recoveries, unavailable sources, and
topology changes. A completed file or upload is not evidence of complete
capture coverage.
