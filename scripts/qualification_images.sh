#!/usr/bin/env bash
# Verify the same-run archive and bind each local image ID to the checked source.
set -euo pipefail
cd "$RUNNER_TEMP/proctoring-candidates"
printf '%s\n' "$GITHUB_SHA" "$GITHUB_RUN_ID" | cmp - source.txt
sha256sum --check --strict images.tar.sha256
docker load -i images.tar
for component in server analysis-worker platform-entitlements; do
  image="proctoring-ci/$component:candidate"
  id=$(docker image inspect --format '{{.Id}}' "$image")
  test "$(docker image inspect --format '{{ index .Config.Labels "org.opencontainers.image.revision" }}' "$id")" = "$GITHUB_SHA"
  echo "$component loaded as $id"
  # Docker may rebuild the manifest index on load. Its layer digests,
  # source revision and image configuration must survive that round trip.
  docker image inspect "$id" | jq -e --arg tag "$image" --slurpfile recorded inspect.json '
    .[0] as $live | any($recorded[0][];
      any(.RepoTags[]; .==$tag or .==("docker.io/"+$tag)) and
      .RootFS.Layers==$live.RootFS.Layers and .Config.Labels==$live.Config.Labels and
      .Config.Entrypoint==$live.Config.Entrypoint and .Config.User==$live.Config.User)' >/dev/null
done
