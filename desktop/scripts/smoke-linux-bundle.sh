#!/usr/bin/env bash
set -euo pipefail

format="${1:?usage: smoke-linux-bundle.sh deb|rpm|appimage PATH [profile|cold-start]}"
package="${2:?usage: smoke-linux-bundle.sh deb|rpm|appimage PATH [profile|cold-start]}"
check_profile="${3:-profile}"
test -f "$package"
package="$(cd "$(dirname "$package")" && pwd -P)/$(basename "$package")"
log_path="${RUNNER_TEMP:-/tmp}/proctoring-linux-${format}-smoke.log"

case "$format" in
  deb)
    package_name="$(dpkg-deb -f "$package" Package)"
    test -n "$package_name"
    sudo dpkg -i "$package"
    app=/usr/bin/proctoring-desktop
    if [[ ! -x "$app" ]]; then
      printf 'DEB %s did not install %s. Installed files:\n' "$package_name" "$app" >&2
      dpkg-query -L "$package_name" >&2 || true
      exit 1
    fi
    launch=("$app")
    ;;
  rpm)
    package_name="$(rpm -qp --queryformat '%{NAME}' "$package")"
    test -n "$package_name"
    sudo rpm -Uvh --nodeps --replacepkgs "$package"
    app=/usr/bin/proctoring-desktop
    if [[ ! -x "$app" ]]; then
      printf 'RPM %s did not install %s. Installed files:\n' "$package_name" "$app" >&2
      rpm -ql "$package_name" >&2 || true
      exit 1
    fi
    launch=("$app")
    ;;
  appimage)
    chmod +x "$package"
    extracted="${RUNNER_TEMP:-/tmp}/proctoring-appimage-smoke-extract"
    rm -rf "$extracted"
    mkdir -p "$extracted"
    (
      cd "$extracted"
      "$package" --appimage-extract >/dev/null
    )
    wrapped="$extracted/squashfs-root/AppRun.wrapped"
    if [[ ! -f "$wrapped" ]]; then
      echo "AppImage is missing its AppRun.wrapped runtime" >&2
      find "$extracted/squashfs-root" -maxdepth 2 -type f -name 'AppRun*' -print >&2 || true
      exit 1
    fi
    elf_magic="$(od -An -tx1 -N4 "$wrapped" | tr -d ' \n')"
    if [[ "$elf_magic" != "7f454c46" ]]; then
      echo "AppImage AppRun.wrapped is not a valid ELF runtime" >&2
      file "$wrapped" >&2 || true
      head -c 160 "$wrapped" >&2 || true
      exit 1
    fi
    # --appimage-extract-and-run avoids requiring a FUSE device on hosted runners.
    launch=("$package" --appimage-extract-and-run)
    ;;
  *)
    echo "Unsupported Linux bundle format: $format" >&2
    exit 2
    ;;
esac

export PROCTORING_SMOKE_LOG="$log_path"
if [[ "$check_profile" == "profile" ]]; then
  export PROCTORING_CHECK_PROFILE=true
else
  export PROCTORING_CHECK_PROFILE=false
fi
xvfb-run -a bash -c '
  set -euo pipefail
  "$@" > "$PROCTORING_SMOKE_LOG" 2>&1 & launcher=$!
  window=""
  for i in $(seq 1 60); do
    window=$(xdotool search --onlyvisible --name Proctoring 2>/dev/null | head -n 1 || true)
    if [[ -n "$window" ]]; then break; fi
    if ! kill -0 "$launcher" 2>/dev/null; then break; fi
    sleep 1
  done
  if [[ -z "$window" ]]; then cat "$PROCTORING_SMOKE_LOG"; exit 1; fi
  app_pid=$(xdotool getwindowpid "$window")
  sleep 2
  kill -0 "$app_pid"
  if [[ "$PROCTORING_CHECK_PROFILE" == "true" ]]; then
    python3 desktop/scripts/assert_smoke_profile.py
  fi
  kill "$app_pid"
  wait "$launcher" || true
' _ "${launch[@]}" || {
  cat "$log_path" >&2
  exit 1
}
