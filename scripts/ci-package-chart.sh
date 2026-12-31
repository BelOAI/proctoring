#!/usr/bin/env bash
# Stage the fMP4 job's exact three images on a disposable KinD network.
# The registry is reachable only from the runner and its test containers.
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]
source_dir="$RUNNER_TEMP/proctoring-candidates"
stage="$RUNNER_TEMP/chart-smoke"
mkdir -p "$stage"
printf '%s\n' "$GITHUB_SHA" "$GITHUB_RUN_ID" | cmp - "$source_dir/source.txt"
(cd "$source_dir" && sha256sum --check --strict images.tar.sha256)
docker load -i "$source_dir/images.tar"

registry=localhost:5000
docker run -d --name chart-registry --network kind -p 127.0.0.1:5000:5000 registry:2
curl -fsS --retry 15 --retry-connrefused http://127.0.0.1:5000/v2/ >/dev/null
for node in $(kind get nodes --name proctoring-chart-smoke); do
  directory="/etc/containerd/certs.d/$registry"
  docker exec "$node" mkdir -p "$directory"
  printf '[host."http://chart-registry:5000"]\n' |
    docker exec -i "$node" tee "$directory/hosts.toml" >/dev/null
done

pins=()
for component in server analysis-worker platform-entitlements; do
  tag="proctoring-ci/$component:candidate"
  echo "Verifying $tag from the checked archive"
  # A containerd index ID can become a single-platform config ID on load.
  # The archive checksum covers the complete config. Compare its execution
  # fields and layer digests independently of Docker's optional empty fields.
  runtime='[.Os, .Architecture, .RootFS.Layers, (.Config.Env // []),
    (.Config.Cmd // []), (.Config.Entrypoint // []), (.Config.User // ""),
    (.Config.WorkingDir // ""), .Config.Labels["org.opencontainers.image.revision"]]'
  jq -ce --arg tag "$tag" ".[] | select(.RepoTags | index(\$tag)) | $runtime" \
    "$source_dir/inspect.json" > "$stage/$component.expected"
  docker image inspect "$tag" | jq -ce ".[0] | $runtime" > "$stage/$component.loaded"
  diff -u "$stage/$component.expected" "$stage/$component.loaded"
  docker image inspect "$tag" --format '{{.Os}}/{{.Architecture}} {{ index .Config.Labels "org.opencontainers.image.revision" }}' |
    grep -Fx "linux/amd64 $GITHUB_SHA"
  repo="$registry/proctoring-ci/proctoring-$component"
  docker tag "$tag" "$repo:candidate"
  docker push --platform linux/amd64 "$repo:candidate"
  digest="$(curl -fsSI -H 'Accept: application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.docker.distribution.manifest.v2+json' \
    "http://127.0.0.1:5000/v2/${repo#*/}/manifests/candidate" |
    awk 'tolower($1) == "docker-content-digest:" { sub(/\r$/, "", $2); print $2 }')"
  [[ "$digest" =~ ^sha256:[0-9a-f]{64}$ ]] || { echo "::error::Missing registry digest for $repo"; exit 1; }
  pins+=("$digest")
  printf '%s@%s\n' "$repo" "$digest" >> "$stage/images.txt"
done

cp -R deploy/chart "$stage/chart"
python3 scripts/pin-release-chart.py "$stage/chart" proctoring-ci "${pins[@]}"
sed -i "s|ghcr.io/proctoring-ci/|$registry/proctoring-ci/|g" "$stage/chart/values.yaml"
helm package "$stage/chart" --destination "$stage"
packages=("$stage"/*.tgz)
[[ ${#packages[@]} == 1 ]]
sha256sum "${packages[0]}"
echo "CHART_SMOKE_PACKAGE=${packages[0]}" >> "$GITHUB_ENV"
