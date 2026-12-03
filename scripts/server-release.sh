#!/usr/bin/env bash
set -euo pipefail

version=${RELEASE_VERSION:?}
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
[[ "$GITHUB_REPOSITORY" == BelOAI/proctoring && "$GITHUB_REF" == refs/heads/main ]]
root="$RUNNER_TEMP/server-release-candidate"
registry=ghcr.io/beloai
chart_repo="$registry/charts/proctoring"
components=(server analysis-worker platform-entitlements)
candidate_tag="ci-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT"

require_digest() {
  [[ "$1" =~ ^sha256:[0-9a-f]{64}$ ]]
}

registry_login() {
  printf '%s' "$GHCR_TOKEN" | oras login ghcr.io -u "$GITHUB_ACTOR" --password-stdin
}

case "${1:-}" in
  build)
    [[ "$ARCH" == amd64 || "$ARCH" == arm64 ]]
    registry_login
    output="$RUNNER_TEMP/server-image-digests-$ARCH.tsv"
    : > "$output"
    for component in "${components[@]}"; do
      repository="$registry/proctoring-$component"
      tag="$repository:$candidate_tag-$ARCH"
      docker buildx build --platform "linux/$ARCH" --load --provenance=false --sbom=false \
        --label "org.opencontainers.image.source=$GITHUB_SERVER_URL/$GITHUB_REPOSITORY" \
        --label "org.opencontainers.image.revision=$GITHUB_SHA" \
        --cache-from "type=gha,scope=server-release-$component-$ARCH" \
        --cache-to "type=gha,mode=max,scope=server-release-$component-$ARCH" \
        --tag "$tag" --file "services/$component/Dockerfile" .
      test "$(docker image inspect "$tag" --format '{{.Os}}/{{.Architecture}}')" = "linux/$ARCH"
      if [[ "$component" == analysis-worker ]]; then
        docker run --rm "$tag" --self-test | tee "$RUNNER_TEMP/analysis-worker-self-test.json"
        jq -e '.result == "pass" and .audio_decode == "pass" and .model_status == "model_unavailable"' "$RUNNER_TEMP/analysis-worker-self-test.json"
      fi
      docker push "$tag"
      digest="$(oras resolve "$tag")"
      require_digest "$digest"
      printf '%s\t%s\t%s\t%s\n' "$component" "$ARCH" "$digest" "$GITHUB_SHA" >> "$output"
    done
    ;;
  candidate)
    mkdir -p "$root"
    registry_login
    declare -A indexes
    for component in "${components[@]}"; do
      repository="$registry/proctoring-$component"
      refs=()
      for arch in amd64 arm64; do
        entry="$(awk -F '\t' -v component="$component" -v arch="$arch" '$1 == component && $2 == arch {print $3 " " $4}' "$RUNNER_TEMP/server-image-digests/server-image-digests-$arch.tsv")"
        read -r digest source <<< "$entry"
        require_digest "$digest"
        test "$source" = "$GITHUB_SHA"
        refs+=("$repository@$digest")
      done
      docker buildx imagetools create --tag "$repository:$candidate_tag" "${refs[@]}"
      index="$(oras resolve "$repository:$candidate_tag")"
      require_digest "$index"
      oras manifest fetch "$repository@$index" | jq -e --arg amd64 "${refs[0]#*@}" --arg arm64 "${refs[1]#*@}" '
        (.manifests | length) == 2 and
        any(.manifests[]; .platform.os == "linux" and .platform.architecture == "amd64" and .digest == $amd64) and
        any(.manifests[]; .platform.os == "linux" and .platform.architecture == "arm64" and .digest == $arm64)
      '
      indexes[$component]="$index"
    done

    chart_dir="$RUNNER_TEMP/proctoring-staged-chart"
    cp -R deploy/chart "$chart_dir"
    python3 scripts/pin-release-chart.py "$chart_dir" beloai \
      "${indexes[server]}" "${indexes[analysis-worker]}" "${indexes[platform-entitlements]}"
    helm lint "$chart_dir"
    helm package "$chart_dir" --version "$version" --app-version "$version" --destination "$root"
    helm template proctoring "$root/proctoring-$version.tgz" \
      --set analysisWorker.enabled=true --set platformEntitlements.enabled=true > "$RUNNER_TEMP/server-release-chart.yaml"
    for component in "${components[@]}"; do
      grep -F "image: $registry/proctoring-$component@${indexes[$component]}" "$RUNNER_TEMP/server-release-chart.yaml"
    done
    if helm template proctoring "$root/proctoring-$version.tgz" --set image.digest='' >/dev/null 2>&1; then
      echo "The release chart accepted an empty server digest" >&2
      exit 1
    fi

    docker run --detach --name server-release-registry -p 127.0.0.1:5000:5000 registry:2
    trap 'docker stop server-release-registry >/dev/null' EXIT
    curl --fail --silent --show-error --retry 15 --retry-connrefused http://127.0.0.1:5000/v2/ >/dev/null
    helm push "$root/proctoring-$version.tgz" oci://127.0.0.1:5000/charts --plain-http
    oras cp --from-plain-http "127.0.0.1:5000/charts/proctoring:$version" "$chart_repo:$candidate_tag"
    chart_digest="$(oras resolve "$chart_repo:$candidate_tag")"
    require_digest "$chart_digest"
    chart_layer="$(oras manifest fetch "$chart_repo@$chart_digest" | jq -er '.layers[] | select(.mediaType == "application/vnd.cncf.helm.chart.content.v1.tar+gzip") | .digest')"
    require_digest "$chart_layer"
    oras blob fetch "$chart_repo@$chart_layer" --output "$RUNNER_TEMP/candidate-chart.tgz"
    cmp "$root/proctoring-$version.tgz" "$RUNNER_TEMP/candidate-chart.tgz"

    jq -n --arg version "$version" --arg sha "$GITHUB_SHA" \
      --arg ci "$GITHUB_SERVER_URL/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID" \
      --arg repo "$registry" --arg chart "$chart_repo@$chart_digest" \
      --arg server "${indexes[server]}" --arg worker "${indexes[analysis-worker]}" --arg platform "${indexes[platform-entitlements]}" '
        def image($name; $digest): {reference: ($repo + "/proctoring-" + $name + "@" + $digest), digest: $digest, platforms: ["linux/amd64", "linux/arm64"]};
        {version: $version, source_sha: $sha, workflow_run_url: $ci,
         images: {server: image("server"; $server), "analysis-worker": image("analysis-worker"; $worker), "platform-entitlements": image("platform-entitlements"; $platform)},
         chart: {reference: $chart}, qualification_scope: "github-actions-disposable-infrastructure"}' > "$root/manifest.json"
    (cd "$root" && sha256sum manifest.json "proctoring-$version.tgz" > SHA256SUMS)
    ;;
  publish)
    registry_login
    (cd "$root" && sha256sum --check --strict SHA256SUMS)
    jq -e --arg sha "$GITHUB_SHA" --arg version "$version" '.source_sha == $sha and .version == $version' "$root/manifest.json" >/dev/null
    mapfile -t refs < <(jq -er '.images[].reference, .chart.reference' "$root/manifest.json")
    test "${#refs[@]}" -eq 4
    for ref in "${refs[@]}"; do
      require_digest "${ref#*@}"
      repository="${ref%@*}"
      if existing="$(oras resolve "$repository:$version" 2>"$RUNNER_TEMP/registry-lookup.log")"; then
        if [[ "$existing" != "${ref#*@}" ]]; then
          echo "$repository:$version already points to a different digest" >&2
          exit 1
        fi
      elif ! grep -Eqi 'manifest unknown|not found|404' "$RUNNER_TEMP/registry-lookup.log"; then
        cat "$RUNNER_TEMP/registry-lookup.log" >&2
        exit 1
      fi
    done
    for ref in "${refs[@]}"; do
      repository="${ref%@*}"
      oras tag "$ref" "$version"
      test "$(oras resolve "$repository:$version")" = "${ref#*@}"
    done

    evidence="$RUNNER_TEMP/server-release-evidence"
    mkdir -p "$evidence" "$RUNNER_TEMP/released-chart"
    printf '%s' "$GHCR_TOKEN" | helm registry login ghcr.io -u "$GITHUB_ACTOR" --password-stdin
    helm pull "oci://$chart_repo" --version "$version" --destination "$RUNNER_TEMP/released-chart"
    cmp "$root/proctoring-$version.tgz" "$RUNNER_TEMP/released-chart/proctoring-$version.tgz"
    anonymous="$RUNNER_TEMP/anonymous-oras.json"
    printf '{}\n' > "$anonymous"
    visibility=true
    for ref in "${refs[@]}"; do
      if ! oras resolve --registry-config "$anonymous" "$ref" >/dev/null 2>&1; then visibility=false; fi
    done
    jq --argjson public "$visibility" '. + {anonymous_access_verified: $public, ghcr_promotion_verified: true}' "$root/manifest.json" > "$evidence/manifest.json"
    cp "$root/proctoring-$version.tgz" "$evidence/"
    (cd "$evidence" && sha256sum manifest.json "proctoring-$version.tgz" > SHA256SUMS)
    {
      echo "## Server and Helm $version"
      echo
      echo "Published the tested digests in GHCR."
      echo
      printf -- '- %s\n' "${refs[@]}"
      echo
      echo "Anonymous access verified for every package: $visibility"
    } >> "$GITHUB_STEP_SUMMARY"
    ;;
  *)
    echo "Usage: $0 build|candidate|publish" >&2
    exit 2
    ;;
esac
