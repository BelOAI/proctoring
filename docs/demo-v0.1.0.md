# Proctoring v0.1.0

GitHub-hosted runners installed and started six demo packages and ran short
recordings with virtual sources on Linux, Windows x64, and Apple Silicon
macOS. [Unsigned desktop demo release](https://github.com/BelOAI/proctoring/releases/tag/v0.1.0)

| System | Installer | Start |
| --- | --- | --- |
| Ubuntu 22.04 or 24.04 | The matching DEB | Install it with your package manager, then open Proctoring Toolkit. |
| RPM Linux | RPM | Install it with your package manager, then open Proctoring Toolkit. |
| Linux x64 | AppImage | Make the file executable and run it. |
| Windows x64 | NSIS EXE | Run the installer, then open Proctoring Toolkit. Windows SmartScreen may flag an unrecognized installer, or a managed device may block it. |
| Apple Silicon macOS | ARM64 DMG | Open the disk image, copy the app to Applications, and open it there. macOS may warn that Apple cannot verify the app. On a demo machine you control, verify the release and follow the per-app instructions from Apple if needed. |

Before installing, compare the SHA-256 of the selected package with both
`SHA256SUMS` and its entry in `build-manifest.json`. Use `sha256sum FILE`
on Linux, `shasum -a 256 FILE` on macOS, or
`Get-FileHash -Algorithm SHA256 FILE` in PowerShell. The manifest also links
the source commit and Actions run. Start from a fresh OS user or disposable
VM for the selected OS. Confirm the Proctoring Toolkit window opens and keep
the package name, digest, OS version, and result with the demo notes.
See [Apple app verification](https://support.apple.com/en-us/102445) and
[Microsoft SmartScreen](https://support.microsoft.com/en-us/windows/security/windows-security/app-browser-control-in-the-windows-security-app).

The demo installers open the toolkit in a separate data profile. Participant
sign-in and recording against a host require a client build configured with
that host's OIDC issuer, client ID, and proctoring API. These generic installers
do not include those settings. The recording checks use virtual sources and
disposable CI services. Physical capture and production operation are outside
the scope of this release.

## Rehearsing the integration

Use [Installed Tauri E2E](../.github/workflows/installed-tauri-e2e.yml) with
the short profile and enable its `demo` input. It runs the virtual-source
installed app matrix and adds a Linux check against disposable PostgreSQL,
S3Mock, and synthetic OIDC. The Linux check interrupts a storage PUT, opens
the same SQLite profile in a new installed process, then checks the final
manifest, the stored bytes, and playback of the recovered object in React
Review. Keep the `installed-demo-recovery.json` and
`installed-demo-review.json` from the same run. Compose tears down the demo
containers and volumes after the job.

For a browser sign-in demo, follow the
[Helm deployment and recording verification](deploying.md) and build a
[desktop installer configured for that environment](../desktop/README.md#connect-to-your-deployment).
Keep the installer digest with the rehearsal results.

For a demo that includes live viewing, run
[Live View Linux E2E](../.github/workflows/live-view-linux-e2e.yml), then
rehearse one viewer joining, receiving a first frame, reconnecting, and
closing the view. Use a disposable demo environment with synthetic accounts
and media throughout.
