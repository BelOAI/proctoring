# Proctoring v0.1.0

An unsigned demo of the desktop toolkit. GitHub-hosted runners installed and
started the six packages, and ran short recording scenarios with virtual sources
on Linux, Windows x64, and Apple Silicon macOS.

| System | Installer | Start |
| --- | --- | --- |
| Ubuntu 22.04 or 24.04 | The matching DEB | Install it with your package manager, then open Proctoring Toolkit. |
| RPM Linux | RPM | Install it with your package manager, then open Proctoring Toolkit. |
| Linux x64 | AppImage | Make the file executable and run it. |
| Windows x64 | NSIS EXE | Run the installer, then open Proctoring Toolkit. |
| Apple Silicon macOS | ARM64 DMG | Open the disk image and copy the app to Applications. |

Use `SHA256SUMS` to verify the downloads. `build-manifest.json` identifies the
source commit and the Actions run that produced and verified the packages.

The demo installers open the toolkit in a separate data profile. Participant
sign-in and recording against a host require a client build configured with
that host's OIDC issuer, client ID, and proctoring API. These generic installers
do not include those settings. The recording checks use virtual sources and
disposable CI services. Physical capture and production operation are outside
the scope of this release.
