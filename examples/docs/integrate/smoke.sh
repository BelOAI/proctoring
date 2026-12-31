#!/usr/bin/env bash
set -euo pipefail

source_dir=$(cd "$(dirname "$0")" && pwd)
if [[ $# -ne 0 && $# -ne 3 ]]; then
  echo "Usage: $0 [typescript-sdk.tgz react-review.tgz python-sdk.whl]" >&2
  exit 2
fi
python_package=https://github.com/BelOAI/proctoring/releases/download/v0.1.7/beloai_proctoring_sdk-0.1.7-py3-none-any.whl#sha256=95f04f3958c09df8138e1f1ee3a65f8937042c42afb65843cf90f9da641f6d0f
if [[ $# -eq 3 ]]; then
  typescript_package=$(cd "$(dirname "$1")" && printf '%s/%s' "$PWD" "$(basename "$1")")
  react_package=$(cd "$(dirname "$2")" && printf '%s/%s' "$PWD" "$(basename "$2")")
  python_package=$(cd "$(dirname "$3")" && printf '%s/%s' "$PWD" "$(basename "$3")")
  for package in "$typescript_package" "$react_package" "$python_package"; do
    test -f "$package"
  done
fi
work_dir=$(mktemp -d)
trap 'rm -rf "$work_dir"' EXIT
tar -C "$source_dir" --exclude='./node_modules' --exclude='./.server-build' --exclude='./dist' --exclude='./.venv' -cf - . | tar -C "$work_dir" -xf -
cd "$work_dir"
npm ci
if [[ $# -eq 3 ]]; then
  npm install --no-audit --no-fund "$typescript_package" "$react_package"
fi
python3 -m venv .venv
.venv/bin/python -m pip install "$python_package"
PYTHON="$work_dir/.venv/bin/python" npm run smoke
