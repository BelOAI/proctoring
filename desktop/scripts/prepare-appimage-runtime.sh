#!/usr/bin/env bash
set -euo pipefail

# Tauri's Linux bundler only checks whether this cache file exists. Pin and
# validate the upstream runtime here so an HTML/XML error page cannot become
# AppRun.wrapped inside an otherwise successful AppImage bundle.
runtime_url="https://github.com/tauri-apps/binary-releases/releases/download/apprun-old/AppRun-x86_64"
runtime_sha256="f30140a43a0a59e46db21bdefdf749b9e9f2c6946e92afabbacf98b8ae73fb4f"
cache_dir="${TAURI_TOOLS_CACHE_DIR:-${HOME}/.cache/tauri}"
runtime_path="${cache_dir}/AppRun-x86_64"

mkdir -p "$cache_dir"
if [[ -f "$runtime_path" ]]; then
  existing_sha256="$(sha256sum "$runtime_path" | cut -d ' ' -f 1)"
  if [[ "$existing_sha256" != "$runtime_sha256" ]]; then
    rm -f "$runtime_path"
  fi
fi

if [[ ! -f "$runtime_path" ]]; then
  download_path="${runtime_path}.download"
  rm -f "$download_path"
  curl --fail --location --retry 5 --retry-all-errors --retry-delay 2 \
    "$runtime_url" --output "$download_path"
  actual_sha256="$(sha256sum "$download_path" | cut -d ' ' -f 1)"
  if [[ "$actual_sha256" != "$runtime_sha256" ]]; then
    echo "Unexpected Tauri AppImage runtime SHA-256: $actual_sha256" >&2
    rm -f "$download_path"
    exit 1
  fi
  mv "$download_path" "$runtime_path"
fi

chmod 0755 "$runtime_path"
elf_magic="$(od -An -tx1 -N4 "$runtime_path" | tr -d ' \n')"
if [[ "$elf_magic" != "7f454c46" ]]; then
  echo "Tauri AppImage runtime is not an ELF binary" >&2
  exit 1
fi
echo "Verified Tauri AppImage runtime: $runtime_sha256"
