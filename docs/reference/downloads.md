# Downloads and compatibility

Use the chart, SDKs, and desktop source bundle from the same release when connecting your application. The stock evaluation installers ship unsigned and contain no organizer connection settings. [Build an installer for your deployment](../record/build-desktop.md).

<!--@include: ../.vitepress/release.generated.md-->

## Verify an installer

1. Download your installer and `SHA256SUMS` from the same release.
2. Run the command for your operating system. Replace `INSTALLER` with the installer filename.

   ::: code-group
   ```sh [Linux]
   sha256sum INSTALLER
   ```
   ```sh [macOS]
   shasum -a 256 INSTALLER
   ```
   ```powershell [Windows]
   Get-FileHash -Algorithm SHA256 INSTALLER
   ```
   :::

3. Compare the displayed SHA-256 with the entry for that file in `SHA256SUMS`. Install the package after the digests match.

Choose the Intel or Apple Silicon DMG matching the Mac. For Windows and Linux portable clients, keep the complete extracted directory together. Organizers can [provision an installation](../record/repack.md) using the toolkit and matching universal input from this release. See [release verification](verification.md) for tested environments.

## Install the SDKs

The TypeScript SDK and React Review packages are available as public release tarballs. Run the following command from your Node.js application. React Review expects React 18 or later.

<!--@include: ../.vitepress/sdk-install.generated.md-->

Use Python 3.11 or later for the Python SDK. Install the wheel in a virtual environment.

<!--@include: ../.vitepress/python-install.generated.md-->

For earlier versions, see the [GitHub release history](https://github.com/BelOAI/proctoring/releases).
