#!/usr/bin/env bash
# The caller supplies a native OCI manifest digest or a loaded Docker image ID.
set -euo pipefail
image=${1:?image digest required}
output=${2:?report path required}
mkdir -p "$(dirname "$output")"
case "$image" in
  ghcr.io/beloai/proctoring-*@sha256:*)
    [[ "$image" =~ ^ghcr\.io/beloai/proctoring-(server|analysis-worker|platform-entitlements)@sha256:[a-f0-9]{64}$ ]]
    docker pull --platform linux/amd64 "$image"
    ;;
  *) [[ "$image" =~ ^sha256:[a-f0-9]{64}$ ]] ;;
esac
id=$(docker image inspect --format '{{.Id}}' "$image")
[[ "$id" =~ ^sha256:[a-f0-9]{64}$ ]]
test "$(docker image inspect --format '{{ index .Config.Labels "org.opencontainers.image.revision" }}' "$id")" = "${RELEASE_SOURCE_SHA:-$GITHUB_SHA}"
work="$RUNNER_TEMP/scanner"
mkdir -p "$work"
if [[ ! -e "$work/trivy.tar.gz" ]]; then
  curl -fsSL --retry 4 -o "$work/trivy.tar.gz" https://github.com/aquasecurity/trivy/releases/download/v0.77.0/trivy_0.77.0_Linux-64bit.tar.gz
fi
echo "c9504e6ff8184b91e8e7266c84ad8538f76347f1e5488e07cb083855883cd9a6  $work/trivy.tar.gz" | sha256sum --check --strict
tar -xzf "$work/trivy.tar.gz" -C "$work" trivy
archive="$(mktemp "$work/image.XXXXXXXX")"
trap 'rm -f -- "$archive"' EXIT
docker save "$id" --output "$archive"
config=$(tar -xOf "$archive" manifest.json | jq -er 'if length==1 then .[0].Config else error("ambiguous archive") end')
config_id="sha256:$(tar -xOf "$archive" "$config" | sha256sum | cut -d' ' -f1)"
echo "Scanning $id (config $config_id)"
"$work/trivy" image --input "$archive" --scanners vuln --format json --no-progress --timeout 10m --output "$output"
# Keep the full findings, including unfixed advisories, and require an actual OS scan.
jq -e --arg id "$config_id" '.Metadata.ImageID == $id and any(.Results[]; .Class=="os-pkgs")' "$output" >/dev/null
jq -r '.Results[].Vulnerabilities[]? | select(.Severity=="HIGH" or .Severity=="CRITICAL") |
       [.VulnerabilityID,.PkgName,.InstalledVersion,.FixedVersion] | @tsv' "$output"
jq -e '[.Results[].Vulnerabilities[]? | select((.Severity=="HIGH" or .Severity=="CRITICAL") and
       ((.FixedVersion // "") | length > 0))] | length == 0' "$output"
