#!/usr/bin/env bash
set -euo pipefail
probe=$(mktemp -d "${RUNNER_TEMP:-/tmp}/proctoring-nsis-probe.XXXXXX")
cat > "$probe/probe.nsi" <<'NSIS'
!include "LogicLib.nsh"
OutFile "probe.exe"
InstallDir "C:\ProctoringNsisProbe"
RequestExecutionLevel user
SilentInstall silent
Section
ReadRegStr $0 HKCU "SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" "pv"
${If} $0 != "135.0.0.0"
SetErrorLevel 3
Quit
${EndIf}
SetOutPath "$INSTDIR"
WriteINIStr "$INSTDIR\proof.ini" "probe" "installed" "yes"
SectionEnd
NSIS
(cd "$probe" && makensis -V1 probe.nsi)
export WINEPREFIX="${RUNNER_TEMP:-/tmp}/proctoring-wine" WINEARCH=win64 WINEDEBUG=-all
# The fixture represents a preinstalled WebView2 runtime for installer checks.
# Populate both registry views, then verify the value through NSIS itself.
for view in 32 64; do
  xvfb-run -a timeout 90s wine reg add 'HKCU\Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}' /v pv /d 135.0.0.0 /f "/reg:$view"
done
xvfb-run -a timeout 90s wine "$probe/probe.exe" /S
grep -F 'installed=yes' "$WINEPREFIX/drive_c/ProctoringNsisProbe/proof.ini"
