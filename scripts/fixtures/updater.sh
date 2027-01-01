#!/usr/bin/env bash
# Produce disposable inputs for the desktop plugin's offline verification API.
# No release secrets, updater URLs, executables or installer packages are used.
set -euo pipefail
umask 077
root="$PWD"
work="$(mktemp -d "${RUNNER_TEMP:?}/updater-fixture.XXXXXXXX")"
trap 'rm -rf -- "$work"' EXIT
(
  cd "$work"
  mkdir src-tauri
  printf 'proctoring synthetic update fixture\n' > payload
  for key in trusted foreign; do
    minisign -G -W -p "$key.pub" -s "$key.key" >/dev/null
  done
  trusted_comment=$'file:payload\tversion:2.0.0'
  minisign -S -s trusted.key -m payload -x valid.sig -t "$trusted_comment"
  minisign -S -s foreign.key -m payload -x foreign.sig -t "$trusted_comment"
  minisign -S -s trusted.key -m payload -x unversioned.sig -t 'file:payload'
  rm -- trusted.key foreign.key
  PROCTORING_UPDATER_PUBLIC_KEY="$(base64 -w0 trusted.pub)" \
  PROCTORING_UPDATE_ENDPOINT_TEMPLATE='https://updates.invalid/{channel}/{{target}}/{{arch}}/{{current_version}}' \
    python3 "$root/desktop/scripts/generate-updater-config.py" staging
)

name=update::tests::signed_update_accepts_only_the_trusted_payload_and_version
UPDATER_FIXTURES="$work" cargo test --locked --color never --manifest-path desktop/src-tauri/Cargo.toml \
  --features ci-updater-qualification --lib -- --exact "$name" --test-threads=1 \
  --format pretty --color never | tee "$work/result.log"
# A missing test or disabled feature must not qualify the build.
grep -Fxq "test $name ... ok" "$work/result.log"
grep -Fq 'test result: ok. 1 passed; 0 failed; 0 ignored;' "$work/result.log"
printf '%s\n' 'Tauri verified the matching fixture and rejected altered content, foreign keys, missing or substituted versions, same-version offers and downgrades. No software was installed.' >> "$GITHUB_STEP_SUMMARY"
