#!/usr/bin/env bash
set -euo pipefail
probe=$(mktemp -d "${RUNNER_TEMP:-/tmp}/proctoring-nsis-probe.XXXXXX")
cat > "$probe/probe.nsi" <<'NSIS'
OutFile "probe.exe"
InstallDir "C:\ProctoringNsisProbe"
RequestExecutionLevel user
SilentInstall silent
Section
SetOutPath "$INSTDIR"
WriteINIStr "$INSTDIR\proof.ini" "probe" "installed" "yes"
SectionEnd
NSIS
(cd "$probe" && makensis -V1 probe.nsi)
export WINEPREFIX="${RUNNER_TEMP:-/tmp}/proctoring-wine" WINEARCH=win64 WINEDEBUG=-all
xvfb-run -a timeout 90s wine "$probe/probe.exe" /S
grep -F 'installed=yes' "$WINEPREFIX/drive_c/ProctoringNsisProbe/proof.ini"
