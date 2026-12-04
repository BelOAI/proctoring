#!/usr/bin/env bash
set -euo pipefail

state=$1
cd "$(dirname "$0")/../../desktop"
features=ci-installed-qualification
config=src-tauri/tauri.installed-e2e.conf.json
flags=()
profile=release
if [[ "${CI:-}" != true ]]; then
  flags+=(--debug)
  profile=debug
fi
case "$(uname -s)" in
  Darwin)
    npx tauri build "${flags[@]}" --features "$features" --config "$config" --bundles app
    app="$state/Proctoring Demo.app"
    ditto "src-tauri/target/$profile/bundle/macos/Proctoring Toolkit.app" "$app"
    executable=$(defaults read "$app/Contents/Info" CFBundleExecutable)
    echo "$app/Contents/MacOS/$executable" > "$state/installed-executable"
    ;;
  Linux)
    npx tauri build "${flags[@]}" --features "$features" --config "$config" --bundles deb
    package=$(find "src-tauri/target/$profile/bundle/deb" -maxdepth 1 -name '*.deb' -print -quit)
    test -n "$package"
    dpkg-deb -x "$package" "$state/installed"
    echo "$state/installed/usr/bin/proctoring-desktop" > "$state/installed-executable"
    ;;
  *)
    echo 'The demo browser journey currently supports macOS and Linux.' >&2
    exit 1
    ;;
esac
test -x "$(cat "$state/installed-executable")"
