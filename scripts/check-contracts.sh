#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
tmp_dir="$(mktemp -d)"
trap 'rm -rf "$tmp_dir"' EXIT
cd "$repo_root"

npx --yes openapi-typescript@7.6.1 docs/openapi.yaml --output "$tmp_dir/openapi.ts"
npx --yes openapi-typescript@7.6.1 docs/platform-entitlements.openapi.yaml \
  --output "$tmp_dir/platform-entitlements.ts"
uvx --from datamodel-code-generator==0.35.0 datamodel-codegen \
  --input docs/openapi.yaml \
  --input-file-type openapi \
  --output "$tmp_dir/openapi_models.py" \
  --output-model-type pydantic_v2.BaseModel \
  --use-standard-collections \
  --use-union-operator \
  --field-constraints \
  --strict-nullable \
  --disable-timestamp

if ! cmp -s "$tmp_dir/openapi.ts" sdks/typescript/src/generated/openapi.ts; then
  diff -u sdks/typescript/src/generated/openapi.ts "$tmp_dir/openapi.ts" || true
  echo "TypeScript OpenAPI types are stale; run scripts/generate-contracts.sh" >&2
  exit 1
fi
if ! cmp -s "$tmp_dir/openapi_models.py" sdks/python/src/proctoring_sdk/generated/openapi_models.py; then
  diff -u sdks/python/src/proctoring_sdk/generated/openapi_models.py "$tmp_dir/openapi_models.py" || true
  echo "Python OpenAPI models are stale; run scripts/generate-contracts.sh" >&2
  exit 1
fi
