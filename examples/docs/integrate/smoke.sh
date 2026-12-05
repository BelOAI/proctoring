#!/usr/bin/env bash
set -euo pipefail

source_dir=$(cd "$(dirname "$0")" && pwd)
work_dir=$(mktemp -d)
trap 'rm -rf "$work_dir"' EXIT
tar -C "$source_dir" --exclude='./node_modules' --exclude='./.server-build' --exclude='./dist' --exclude='./.venv' -cf - . | tar -C "$work_dir" -xf -
cd "$work_dir"
npm ci
python3 -m venv .venv
.venv/bin/python -m pip install \
  https://github.com/BelOAI/proctoring/releases/download/v0.1.4/beloai_proctoring_sdk-0.1.4-py3-none-any.whl
PYTHON="$work_dir/.venv/bin/python" npm run smoke
