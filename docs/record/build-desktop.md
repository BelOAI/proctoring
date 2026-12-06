# Build an installer for your deployment

Build from the source revision paired with your API release on the target operating system. Start with [the versioned desktop source bundle](../reference/downloads.md) or check out its source tag. Install Node.js 22, Rust 1.90 or later, and the [Tauri system dependencies](https://v2.tauri.app/start/prerequisites/).

## Configure the build

1. [Register the native OIDC client](../integrate/connect-identity-provider.md). Use a public client with PKCE and the redirect URI `proctoring://oauth/callback`.
2. Provide the following values through the build environment. The installed application uses these values to connect to your deployment.

   | Variable | Value |
   | --- | --- |
   | `PROCTORING_OIDC_ISSUER` | The URL in the access token's `iss` claim. |
   | `PROCTORING_OIDC_CLIENT_ID` | The public native client ID. |
   | `PROCTORING_API_BASE` | The HTTPS API URL including `/v1`. |
   | `PROCTORING_OIDC_AUDIENCE` | Optional audience parameter for the authorization request. Configure the same audience in the API. |
   | `OIDC_PROCTORING_CLAIM_PATH` | Optional claim path. Match the server setting. The default is `ext.proctoring`. |

3. Install the build dependencies for your operating system.

   - On Linux, install GTK 3, WebKitGTK 4.1, PipeWire, D-Bus, ALSA, FFmpeg development libraries, and Clang and libclang. The running app needs a graphical desktop and a Secret Service keyring.
   - On macOS, install Xcode command-line tools and run `rustup component add llvm-tools`.
   - On Windows, use the Rust MSVC toolchain and install WebView2.

4. From the repository or source bundle, open `desktop/` and run `npm ci`. Run the Tauri build for the intended package, for example a Debian package for Ubuntu.

   ```sh
   npm run tauri build -- --bundles deb \
     --config src-tauri/tauri.release-unsigned.conf.json
   ```

   Use `dmg` for macOS or `nsis` for Windows. For PowerShell, enter the command on one line. This configuration produces an unsigned evaluation installer.

5. Open the bundle path printed by Tauri. On a clean test device, [install the desktop app](install-desktop.md) and open **Session**. Verify **Continue in browser** opens your issuer and returns to an assigned test session.

## Hand off to the final deployer

Provide the unsigned packages, their SHA-256 checksums, the source commit,
build workflow run, package version, target OS and architecture, and public
organizer configuration. Record the configuration inputs used for the build
without including secrets. The final deployer owns signing, notarization,
signed update feeds, and distribution. Record the hashes of the final packages
with their corresponding unsigned build provenance.

## Verify the deployer's signed update channel

Configure `PROCTORING_UPDATE_ENDPOINT_TEMPLATE` with an HTTPS endpoint containing `{channel}`, `{{target}}`, `{{arch}}`, and `{{current_version}}`. Set `PROCTORING_UPDATER_PUBLIC_KEY` and put `TAURI_SIGNING_PRIVATE_KEY` in the trusted build environment. Provide the private key password there if required by your key.

The final deployer runs `npm run build:tauri -- staging` to produce the staging
update artifacts. Use `stable` for the stable channel. Complete the operating
system's code-signing and notarization process before distribution. On a clean
device, verify installation and sign-in. Serve an update in staging with an
invalid signature and verify rejection, then serve the matching valid signature
and verify installation. Retain the report with the final installer hashes.

If you package a branded wrapper, pass its Tauri config overlay using
`npm run build:tauri -- staging --config HOST_BRANDING_JSON`. Replace
`HOST_BRANDING_JSON` with the overlay's absolute path. The build applies the
channel's updater settings after the branding overlay.

### Reproduce the Windows NSIS build with Docker

From the repository root, run `bash scripts/build-nsis-docker.sh`. It uses
Ubuntu 24.04 amd64, LLVM 22, Rust 1.100.0 and cargo-xwin 0.24.2, compiles a
Windows resource probe, builds the isolated test installer and checks its
installation under Wine. The unsigned installer is copied to
`target/qualification/nsis-docker`. Docker volumes named `proctoring-nsis-*`
retain dependencies and build outputs for retries. On Apple Silicon this runs
under amd64 emulation; stop competing workloads to make memory available.
Wine does not qualify WebView2 or physical Windows capture.

The cross build explicitly selects static VC runtime with the Windows system
UCRT, matching Tauri's default linkage. Both `wine64` and `wine32:i386` are
required: the NSIS bootstrapper is 32-bit even when it installs an x64 payload.
A minimal installer probe checks that Wine can execute NSIS before the full
application build. Apple Silicon's amd64 emulation must also support Wine's
address-space requirements; hosted CI performs this check on native amd64.
