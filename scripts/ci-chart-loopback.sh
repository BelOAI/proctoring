#!/usr/bin/env bash
# Helm post-renderer for the isolated chart fixture only. The real worker
# requires HTTPS except on loopback. Give it a local proxy to the test API
# without changing the chart or weakening production URL validation.
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cat > "$work/input.yaml"
cat > "$work/kustomization.yaml" <<'YAML'
apiVersion: kustomize.config.k8s.io/v1beta1
kind: Kustomization
resources: [input.yaml]
patches:
  - target:
      kind: StatefulSet
      name: proctoring-analysis-worker
    patch: |-
      - op: add
        path: /spec/template/spec/containers/-
        value:
          name: api-loopback
          image: python:3.12-alpine
          securityContext:
            allowPrivilegeEscalation: false
            readOnlyRootFilesystem: true
            capabilities:
              drop: [ALL]
          command:
            - python3
            - -B
            - -c
            - |
              import asyncio

              async def copy(reader, writer):
                  try:
                      while chunk := await reader.read(65536):
                          writer.write(chunk)
                          await writer.drain()
                  finally:
                      writer.close()

              async def forward(reader, writer):
                  incoming, outgoing = await asyncio.open_connection("proctoring", 8080)
                  await asyncio.gather(copy(reader, outgoing), copy(incoming, writer))

              async def main():
                  server = await asyncio.start_server(forward, "127.0.0.1", 18080)
                  await server.serve_forever()

              asyncio.run(main())
YAML
kubectl kustomize "$work"
