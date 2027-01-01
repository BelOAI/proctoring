# Repack a universal Proctoring distribution

Starting with 0.1.7 the ordinary client ships without a trusted server. The organizer provisions a pristine executable before OS signing. The same release supports independent installations. No private key, client secret, model, database, account, portal or entitlement is embedded. A configured client still requires a signed participant grant accepted by its own API.

## Obtain the exact release

Use the release desktop toolkit archive or a trusted checkout of the release tag. Python 3.11+, Node.js 22.23.4 or a later 22.x release, npm, Cargo on PATH for metadata and the native Tauri packaging dependencies are needed. The tool calls only the installed Tauri CLI's bundle command. It loads icons, package metadata, platform settings and the JSON schema from that checkout. No Rust, frontend or capture build runs. The input is the executable in the matching repack archive, not a modified installer. Keep the original installation packages for auditing.

Run from a clean directory with no local configuration overrides. On Windows use Git Bash with native Windows Python, Node, Cargo and the WebView2 runtime. Install Xcode command line tools on macOS. On Linux use x64 Ubuntu matching the target, with WebKitGTK 4.1, GTK 3, librsvg, patchelf, file, curl, rpm, libfuse2 and the runtime libraries used by the client. AppImage packaging also downloads the pinned Tauri runtime. Use Ubuntu 22.04 for AppImage and RPM.

```sh
repo=BelOAI/proctoring
mkdir inputs
gh release download v0.1.7 --repo "$repo" -D inputs -p SHA256SUMS -p 'repack-*.bin.gz' -p 'repack-*.json' -p 'proctoring-desktop-toolkit-*.tar.gz' -p 'installation.schema.json'
gh attestation verify inputs/SHA256SUMS --repo "$repo"
(cd inputs && grep '  ./proctoring-desktop-toolkit-0.1.7.tar.gz$' SHA256SUMS | shasum -a 256 -c -)
tar xzf inputs/proctoring-desktop-toolkit-0.1.7.tar.gz
cd proctoring-desktop-toolkit
python3 scripts/verify_desktop_toolkit.py .
npm ci --prefix desktop
cp desktop/src-tauri/installation/alpha.json installation.json
```

Authenticate the checkout and checksum list independently. A hash distributed beside an untrusted binary alone is insufficient. Keep the matching `repack-<target>.json` next to the compressed executable. The current source tool verifies both entries in SHA256SUMS, checks the report against the toolkit version, commit and target, and compares the decompressed executable with the recorded digest before running it. A source checkout uses its Git HEAD. An extracted toolkit uses desktop-toolkit.json.

The current tool publishes a fresh output directory only after bundling succeeds. Keep repack.json and SHA256SUMS with the package. The report links the source commit, input archive, base executable, profile, provisioned executable before bundling and output file digests. Record final signatures and post-signing digests separately. Earlier tools including the 0.1.7 release have a shorter report and only check the input archive against SHA256SUMS. Always start from the universal input when changing configuration.

## Installation schema v1

Edit installation.json with your public settings. The authoritative JSON Schema is desktop/src-tauri/installation/installation.schema.json, also attached to the release. Unknown properties, duplicate names, invalid types and noncanonical endpoints are rejected. Use lowercase ASCII DNS names, canonical HTTPS URLs, explicit non-default ports only, and paths containing letters, digits, dots, slashes, underscores, tildes or hyphens. No IP literals, credentials, dot segments, query, fragment or percent encoding. The whole canonical UTF-8 document must fit the 8192-byte slot including its marker, digest and terminator.

| Field | Meaning |
| --- | --- |
| schema_version | Integer 1 |
| installation_id | Stable lowercase slug of at most 64 characters |
| display_name | Window title prefix, 1 to 80 characters. The issuer is also displayed |
| api_base | API root including /v1, without a trailing slash |
| issuer | Exact discovery and JWT issuer including any trailing slash |
| client_id | Public native client ID |
| audience | Authorization request audience and expected signed access token audience |
| claim_path | Dot-separated object path containing entitlements. Match OIDC_PROCTORING_CLAIM_PATH on the API |
| managed_linux | Optional boolean, false by default. Enable only with the managed transfer service |

Installation identity and trust settings namespace credentials and journals. Finish pending uploads before changing them. Changing only the display name preserves that namespace. The upstream bundle ID, icon, installer names and registered scheme remain compatible. Only one installed scheme handler is supported per OS account. Use separate OS accounts for concurrent installations. Never distribute an untrusted executable. The embedded SHA-256 detects corruption, while the downstream signature authenticates the executable. Neither sidecar files nor launch links set trust settings.

Register a public native client for [PKCE S256](https://www.rfc-editor.org/rfc/rfc7636.html), openid and Authorization Code. Use the exact installed callback `proctoring://oauth/callback` and the [loopback callback with dynamic port](https://www.rfc-editor.org/rfc/rfc8252.html#section-7.3) `http://127.0.0.1:{port}/oauth/callback`. Publish [OIDC discovery](https://openid.net/specs/openid-connect-discovery-1_0.html) and HTTPS endpoints. The API uses OIDC_ISSUER, OIDC_AUDIENCE and OIDC_JWKS_URL. Use signed JWT access tokens with supported RSA algorithms and the participant grant. Opaque access tokens need an issuer-side adapter. No vendor-specific login or portal is required.

## Package on the target platform

Use the matching machine architecture for each command. The Windows command emits both a current-user NSIS installer and portable ZIP. The AppImage command also emits the portable tar.gz. Each Linux package uses its own input.

```sh
python3 scripts/repack.py windows-nsis-x64 --source ../inputs --config installation.json --out out-win
python3 scripts/repack.py macos-dmg-arm64 --source ../inputs --config installation.json --out out-arm
python3 scripts/repack.py macos-dmg-x64 --source ../inputs --config installation.json --out out-intel
python3 scripts/repack.py linux-appimage --source ../inputs --config installation.json --out out-image
python3 scripts/repack.py linux-deb-ubuntu-22.04 --source ../inputs --config installation.json --out out-jammy
python3 scripts/repack.py linux-deb-ubuntu-24.04 --source ../inputs --config installation.json --out out-noble
python3 scripts/repack.py linux-rpm --source ../inputs --config installation.json --out out-rpm
```

On Windows, use sha256sum -c - in place of shasum -a 256 -c - if needed. If Python is installed as python on Windows, use that name. The startup probe verifies the exact profile digest before packaging. Test the resulting installed and portable versions on clean accounts. Exercise consent, denial, interrupted recording, offline restart and receipt reconciliation. A probe alone does not qualify a deployment.

## Signing and distribution

All repack outputs are unsigned evaluation packages. macOS applies an ad hoc signature to permit local execution. No upstream OS signature, notarization ticket, attestation or update signature extends to changed bytes. Keep signing keys outside the profile and build logs.

- Windows deployment builds must Authenticode-sign and timestamp the provisioned executable before ZIP and NSIS creation. Integrate your signing step immediately after prepare in package, configure the Tauri Windows signing command for the installer and uninstaller and remove the no-sign option for the signed build. Verify all executable signatures with signtool verify /pa /v.
- macOS deployment builds must sign nested code inside out and sign the app with Developer ID Application, hardened runtime, timestamp and reviewed camera/audio entitlements. Submit the signed app archive through xcrun notarytool submit with a keychain profile and --wait. Staple and verify the app. Recreate the DMG from that app, sign and notarize the DMG, then staple it. Validate with codesign --verify --deep --strict, xcrun stapler validate and Gatekeeper on a clean host.
- Linux deployment builds should sign RPMs and repository metadata and publish detached signatures for portable archives, AppImages and checksums. Regenerate checksums after all signing. Updater artifacts remain disabled.

## Optional managed Linux transfer

If build-manifest.json lists `managed_transfer`, download the matching `proctoring-transfer-<version>-linux-x64.tar.gz` and verify its SHA-256 against the authenticated checksum list. The archive contains the daemon, system unit, environment template, installation instructions and transfer-build.json. The v0.1.7 prerelease predates this archive. For that release use the full source checkout at its tag and build with `cargo build --locked --release -p proctoring-client-core --bin proctoring-transferd`. Desktop repack remains independent of this step.

Follow the service archive's README.md on the managed workstation. Set PROCTORING_API_BASE to the exact provisioned api_base. The quota defaults to 20 GiB. Restrict the proctoring-upload group to trusted workstation users. Enable the service before provisioning with `managed_linux` set to true. The state directory pins one API on first start. A different installation requires its own queue. The desktop packages do not activate a system service by default.

The service accepts only finalized media bytes and an upload capability. It retries acknowledged transfers independently. The desktop retains its copy pending a verified receipt. Events, participant confirmation and final manifest remain desktop operations. Never wipe the participant profile until reconciliation. Test outage, logout, reboot, quota exhaustion and account turnover before rolling out.

### Optional managed recording

Use the matching Linux service archive on registered hosts. Its README documents the machine authorization file, separate issuer, pre-login diagnostics and SSH commands. Install the visible user recorder and the control socket separately. Keep machine credentials out of repack inputs and public images. See the [managed recording guide](https://github.com/BelOAI/proctoring/blob/main/deploy/linux/README.md#managed-recording-over-ssh).
