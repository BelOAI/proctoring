#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

npx --yes openapi-typescript@7.6.1 docs/openapi.yaml \
  --output sdks/typescript/src/generated/openapi.ts
uvx --from datamodel-code-generator==0.35.0 datamodel-codegen \
  --input docs/openapi.yaml \
  --input-file-type openapi \
  --output sdks/python/src/proctoring_sdk/generated/openapi_models.py \
  --output-model-type pydantic_v2.BaseModel \
  --use-standard-collections \
  --use-union-operator \
  --field-constraints \
  --strict-nullable \
  --disable-timestamp
