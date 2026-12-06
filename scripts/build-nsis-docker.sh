#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p target/qualification/nsis-docker
docker build --platform linux/amd64 -f scripts/nsis-build.Dockerfile -t proctoring-ci/nsis-build:local .
docker run --rm --platform linux/amd64 --name proctoring-nsis-build \
  -v "$PWD:/workspace" \
  -v proctoring-nsis-node:/workspace/desktop/node_modules \
  -v proctoring-nsis-target:/build \
  -v proctoring-nsis-cargo:/root/.cargo/registry \
  -e CARGO_TARGET_DIR=/build -e CARGO_BUILD_JOBS=2 \
  proctoring-ci/nsis-build:local bash -lc '
    set -euo pipefail
    export PATH=/root/.cargo/bin:/usr/lib/llvm-22/bin:$PATH
    printf "1 RCDATA { 1, 2, 3 }\n" > /tmp/probe.rc
    llvm-rc /fo /tmp/probe.res /tmp/probe.rc
    file /tmp/probe.res | grep -F "MSVC .res"
    bash /workspace/scripts/check-wine-nsis.sh
    npm ci
    export RUSTFLAGS="-C target-feature=+crt-static -C link-arg=/NODEFAULTLIB:libucrt.lib -C link-arg=/DEFAULTLIB:ucrt.lib"
    npx tauri build --runner cargo-xwin --target x86_64-pc-windows-msvc --bundles nsis --config src-tauri/tauri.ci-test.conf.json
    installer=$(find /build/x86_64-pc-windows-msvc/release/bundle/nsis -name "*.exe" -type f -print -quit)
    test -n "$installer"
    export WINEPREFIX=/tmp/proctoring-wine WINEARCH=win64 WINEDEBUG=-all
    xvfb-run -a wine reg add "HKLM\Software\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" /v pv /d 135.0.0.0 /f
    xvfb-run -a timeout 90s wine "$installer" /S "/D=C:\ProctoringSmoke"
    installed=$(find "$WINEPREFIX/drive_c/ProctoringSmoke" -iname "proctoring*.exe" -type f -print -quit)
    file "$installed" | grep -F "PE32+ executable"
    cp "$installer" /workspace/target/qualification/nsis-docker/
    sha256sum "$installer"
  '
