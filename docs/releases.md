# Downloads and compatibility

The stock desktop installers open in evaluation mode without a host connection. For participant sign-in and recording, use the [organizer-configured build](desktop.md). The downloadable macOS installer targets Apple Silicon. Intel macOS is a source-build target.

<!--@include: ./.vitepress/release.generated.md-->

## Verify an installer

Download its file and `SHA256SUMS` from the same release. Compare the displayed digest with the checksum for that filename before opening the installer.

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

The packages are unsigned evaluation builds. Published qualification covers virtualized CI. See the [supported workflows and evidence](qualification.md) and [release process](releasing.md).

## Earlier releases

- [All GitHub releases](https://github.com/BelOAI/proctoring/releases)
