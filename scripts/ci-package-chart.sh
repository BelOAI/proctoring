#!/usr/bin/env bash
# Stage the fMP4 job's exact three images on a disposable KinD network.
# The registry is reachable only from the runner and its test containers.
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]
source_dir="$RUNNER_TEMP/proctoring-candidates"
stage="$RUNNER_TEMP/chart-smoke"
mkdir -p "$stage"
printf '%s\n' "$GITHUB_SHA" "$GITHUB_RUN_ID" | cmp - "$source_dir/source.txt"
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
  expected="$(jq -er --arg tag "$tag" '.[] | select(.RepoTags | index($tag)) | .Id' "$source_dir/inspect.json")"
  [[ "$(docker image inspect "$tag" --format '{{.Id}}')" == "$expected" ]]
  [[ "$(docker image inspect "$tag" --format '{{ index .Config.Labels "org.opencontainers.image.revision" }}')" == "$GITHUB_SHA" ]]
  repo="$registry/proctoring-ci/proctoring-$component"
  docker tag "$tag" "$repo:candidate"
  docker push "$repo:candidate"
  digest="$(docker image inspect "$repo:candidate" --format '{{json .RepoDigests}}' |
    jq -er --arg prefix "$repo@" 'map(select(startswith($prefix))) | unique | select(length == 1) | .[0] | split("@")[1]')"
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
