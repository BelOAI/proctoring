# Set up the analysis worker

The optional queue worker processes eligible post-session analysis jobs. It
uses a server-issued, task-scoped credential and writes results through the
server API. It does not connect directly to PostgreSQL or object storage.

## Prepare the shared secret

The API and worker must receive the same `ANALYSIS_WORKER_SECRET`, at least 32
bytes long. The API needs this secret even while the worker is disabled. If it
was already configured during [server deployment](deploy-with-helm.md), reuse
it. Do not rotate it independently on only one side.

Create a worker Secret env file outside the checkout:

```dotenv
ANALYSIS_WORKER_SECRET=REUSE_THE_SERVER_VALUE
PROCTORING_API_BASE=https://proctoring.example.com
```

`PROCTORING_API_BASE` is the trusted HTTPS API origin without `/v1`. Use an
internal HTTPS Service origin when available. Keep this Secret separate from
the database and migration Secrets.

```sh
kubectl -n proctoring create secret generic proctoring-analysis-worker-secrets \
  --from-env-file=/secure/path/analysis-worker.env
```

## Enable queue processing

Set the following in the Helm values file:

```yaml
analysisWorker:
  enabled: true
  replicaCount: 1
  concurrency: 1
  existingSecret: proctoring-analysis-worker-secrets
  state:
    size: 5Gi
```

Keep concurrency at one. The chart rejects other values. Each replica needs
its own persistent SQLite WAL state volume. Do not share that volume between
replicas. `PROCTORING_API_BASE` and `ANALYSIS_WORKER_SECRET` are required in
the worker Secret. Apply the values change with the same pinned chart version
and confirm the StatefulSet pod becomes Ready:

```sh
helm upgrade --install proctoring oci://ghcr.io/beloai/charts/proctoring \
  --version 0.1.4 --namespace proctoring --values /secure/path/proctoring-values.yaml \
  --wait --timeout 10m
kubectl -n proctoring rollout status statefulset/proctoring-analysis-worker --timeout=5m
```

## Configure approved models

The worker does not download or bundle model weights. Keep the worker disabled
until the selected model and inference runtime are available and approved for
your deployment. Configure model bytes through a read-only PVC, then pin the
model ID and SHA-256 in the values file. For Whisper transcription:

```yaml
analysisWorker:
  models:
    existingClaim: approved-analysis-models
    mountPath: /models
    whisper:
      enabled: true
      fileName: approved-whisper.bin
      id: host-approved-model-id
      sha256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
```

Replace every sample with the host-approved artifact name, identifier, and
exact digest from the deployment's [model manifest](../model-manifest.json)
and [provenance record](../reference/analysis-capabilities.md). The chart verifies required
fields and digest syntax, while the runtime verifies model bytes. The published
v0.1.4 worker supports speech-overlap graph inspection. To qualify inference
on a build that supports the model contract, place the approved ONNX Runtime
library on the same read-only mount and set `speechOverlap.runtimeFileName`
and `speechOverlap.runtimeSha256`. Direct worker configuration uses
`PROCTORING_ONNXRUNTIME_LIBRARY` for the absolute path and
`PROCTORING_ONNXRUNTIME_LIBRARY_SHA256` for its digest. Mount the actual
library file so the worker can verify its bytes before loading it.

Set `speechOverlap.contract` or `PROCTORING_SPEECH_OVERLAP_MODEL_CONTRACT`
to `overlap-probability-20ms-v1` only for an approved export with that contract.
See the [speech-overlap model contract](../reference/analysis-capabilities.md#speech-overlap-model-contract).

### Persistent state in Kubernetes

The chart prepares `/var/lib/proctoring-analysis/worker` as UID 10001 with
mode 0700. A fresh PVC can be owned by root; the worker creates its own private
subdirectory without requiring a root container. An init container moves
legacy `session-*.sqlite3` files and their WAL/journal companions from the PVC
root into that directory using renames on the same volume. It stops on a
conflicting destination instead of overwriting pending results. Existing
scratch files are preserved.

When reverting to an older chart, preserve
`PROCTORING_WORKER_STATE_DIR=/var/lib/proctoring-analysis/worker` through
`analysisWorker.extraEnv`. Stop the worker before manually resolving a state
conflict; keep both copies until the pending results have been reconciled.

An explicit `PROCTORING_WORKER_STATE_DIR` in `analysisWorker.extraEnv`
preserves the operator's existing path and disables automatic migration.
For that configuration, provision a private directory writable by UID 10001
before starting the worker.

### TLS trust for private API endpoints

The worker loads platform CA roots. For an API signed by a private CA, mount
an appropriate PEM trust bundle read-only and set `SSL_CERT_FILE` through
`analysisWorker.extraEnv`. Include every CA needed by the API and storage
endpoints. HTTPS certificate and hostname verification remain enforced.
