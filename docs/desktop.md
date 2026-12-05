# Desktop setup and participant journey

The Proctoring desktop toolkit handles participant sign-in, capture, local
recovery, and evidence submission. The organizer supplies the identity provider
and API configuration at build time. The generic evaluation installers have no
host connection settings; the app reports that it is not configured until it is
built for an organizer's deployment.

## Prepare the deployment and identity provider

Deploy a healthy [Helm release](deploying.md#kubernetes-quickstart) and use the
same source revision as the API deployment. Register a **public native OIDC
client** with Authorization Code flow, PKCE S256, `openid` scope, and token
endpoint authentication `none`. Register the exact redirect URI
`proctoring://oauth/callback`. The issuer must issue a signed JWT access token
with the API audience and a participant entitlement. See [issuer and claim
setup](platform-integration.md) and the [OIDC claim reference](oidc-claims.md).

Configure these build variables in the trusted build environment:

| Variable | Value |
| --- | --- |
| `PROCTORING_OIDC_ISSUER` | Issuer URL, such as `https://id.example.com`; discovery is read from `<issuer>/.well-known/openid-configuration`. |
| `PROCTORING_OIDC_CLIENT_ID` | Public native client ID. |
| `PROCTORING_API_BASE` | HTTPS API URL including `/v1`, such as `https://proctoring.example.com/v1`. |
| `PROCTORING_OIDC_AUDIENCE` | Optional authorization-request audience parameter. The returned token must still contain the API's configured audience. |
| `OIDC_PROCTORING_CLAIM_PATH` | Optional dot-separated claim path, matching the server. Default: `ext.proctoring`. |

These values are compiled into the application. Treat the output bundle as
specific to that deployment. Do not put a client secret in the desktop build;
this is a public native client.

## Build and install

Build on the target operating system with the source revision paired with the
API, Node.js 22, Rust 1.90 or newer, and the native toolchain. Builds require
network access to resolve the pinned dependencies. See the [installer
workflow](../.github/workflows/desktop-installers.yml) and [Tauri
prerequisites](https://v2.tauri.app/start/prerequisites/).

On Linux, install the GTK 3, WebKitGTK 4.1, PipeWire/libspa, D-Bus, ALSA, FFmpeg
(libav) development libraries, Clang/libclang, and the standard C/C++ build
tools. The app requires a graphical desktop session and an available Secret
Service keyring. Ubuntu 22.04 and 24.04 have CI build coverage; the declared
Linux implementation target is x64 glibc 2.35 or newer. DEB builds are shown
below. RPM and AppImage are supported bundle formats, but their published
availability and qualification depend on the release artifacts.

On macOS, install Xcode command-line tools and add Rust's `llvm-tools`
component (`rustup component add llvm-tools`). The app targets macOS 13 or newer
on Intel and Apple Silicon when built natively for that architecture. The
installer workflow currently builds and cold-starts an Apple Silicon DMG.

On Windows, use the MSVC Rust toolchain and install WebView2. The supported
implementation target is Windows 10/11 x64; the installer workflow builds and
cold-starts an x64 NSIS installer. Install the package for the signed-in user
and launch it once to register the `proctoring` URL handler.

Set the connection variables before building. From the repository root, use
these commands for unsigned evaluation packages:

```sh
cd desktop
npm ci
export PROCTORING_OIDC_ISSUER=https://id.example.com
export PROCTORING_OIDC_CLIENT_ID=proctoring-desktop
export PROCTORING_API_BASE=https://proctoring.example.com/v1

# Ubuntu DEB
npm run tauri build -- --bundles deb --config src-tauri/tauri.release-unsigned.conf.json

# macOS DMG (build on the target architecture)
npm run tauri build -- --bundles dmg --config src-tauri/tauri.release-unsigned.conf.json
```

On Windows, use PowerShell from the repository root:

```powershell
Set-Location desktop
npm ci
$env:PROCTORING_OIDC_ISSUER = "https://id.example.com"
$env:PROCTORING_OIDC_CLIENT_ID = "proctoring-desktop"
$env:PROCTORING_API_BASE = "https://proctoring.example.com/v1"
npm run tauri build -- --bundles nsis --config src-tauri/tauri.release-unsigned.conf.json
```

Install the artifact printed by Tauri, usually under
`desktop/src-tauri/target/release/bundle/`. These unsigned evaluation packages
disable updater artifacts. They are not signed or notarized; use your
organization's signing and notarization process before production distribution.
The [stock installers](releases.md) ship unsigned and without host connection settings.

For a signed staging or stable update-channel build, use
`npm run build:tauri -- staging` or `npm run build:tauri -- stable` with the
required endpoint template, public updater key, and signing key configured as
described in the [desktop implementation guide](../desktop/README.md#desktop-internals).
The client checks for updates only after the user chooses the update action.

## Participant journey

1. Install and open the deployment-configured application. Select **Sign in**.
   The app opens the system browser. A host assessment page can launch the app
   with `proctoring://launch`, or select an eligible grant with
   `proctoring://launch?entitlement_id=<url-encoded-entitlement-id>`.
2. Complete OIDC sign-in and return to the desktop app. If admission is
   temporarily unavailable, retry from the app; it reuses the pending
   admission. Credentials remain in the operating system keyring, not the web
   view or local SQLite database.
3. Select only the permitted capture sources and accept the system permission
   prompts. Permission requirements vary by platform below. Start recording
   after the selected sources are available.
4. Select **Stop recording**, then **Submit session**. Uploads can continue
   during and after recording. Keep the app's local evidence until the server
   confirms the completed manifest and receipt. If connectivity fails, use
   **Retry uploads** after reconnecting and wait for confirmation before
   removing local files.
5. Send the session ID to the host platform's authorized reviewer workflow.
   Follow the [review journey](review.md) to verify playback and add notes.

## OS permissions and capture behavior

| Platform | Permission and setup guidance |
| --- | --- |
| Linux X11 | Allow the app to access the selected displays and capture devices in the desktop session. Ensure the intended display and audio devices are available. |
| Linux Wayland | Respond to the desktop ScreenCast portal dialog and keep each selected display available. PipeWire access is mediated by the portal. Microphone and camera access depends on the desktop portal/device configuration. |
| macOS 13+ | Approve Screen Recording and microphone/camera access when macOS prompts. If access was denied, review the app's entries in System Settings > Privacy & Security and restart capture after changing permission. System audio is available only through the selected ScreenCaptureKit display stream. |
| Windows 10/11 | Allow camera and microphone access in Windows Privacy settings when required. Select available displays and devices in the app; capture availability can be constrained by system policy or device privacy settings. |

The toolkit reports unavailable or permission-required sources in its source
status and diagnostics. A missing permission does not imply that the source was
captured. The app records coverage and interruption events so reviewers can see
where capture was unavailable or discontinuous.

## Recovery and receipt

The Rust process stores session metadata and a durable event outbox in SQLite
WAL under the OS application data directory. Credentials are stored in the OS
keyring. Finalized media segments are queued locally and uploaded in the
background; pending items survive app restarts. If the app or machine stops
while recording, startup recovery reconciles validated artifacts where possible
and records unavailable coverage for interrupted segments. Orphaned or
ambiguous files are preserved rather than silently deleted; depending on the
platform they can block completion until resolved.

**Submit session** persists a request that resumes after restart. The client
submits the manifest after every segment has a server-confirmed upload receipt.
The server's completed manifest receipt is distinct from media validation and
review status. Keep local media until a receipt is shown and your retention
policy permits cleanup. Use the app's **Diagnostics** section to inspect source
availability, pending uploads, and technical failure details. Do not include
signed media URLs or access tokens in support reports.

## Support and qualification

For connection and upload issues, first check the app's Diagnostics, then
confirm OIDC discovery/token endpoints and the API/storage endpoints are
reachable from the participant machine. See [deployment troubleshooting](deploying.md#troubleshooting).

OS support reflects implementation and CI coverage, not full qualification of
every physical device or packaged capture path. The current target matrix,
known gaps, and qualification status are in the [desktop implementation
guide](../desktop/README.md#desktop-internals) and [qualification
matrix](qualification.md).
