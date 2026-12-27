# Docker fixture recording and live-view check

Build `proctoring-ci/server:candidate` from the candidate revision using
`services/server/Dockerfile`, then run from the repository root:

```sh
bash scripts/live-archive-bench/run.sh 5000 50
```

Arguments independently select recordings (1–5000) and live viewers (1–50,
no greater than recordings). This uses the existing isolated PostgreSQL,
S3Mock and LiveKit Compose fixture. It does not qualify production capacity:
each recording uploads two fixture batches from one display, camera and mic.
Admission concurrency is 20 and archive concurrency is 16. No synthetic
control driver's safety bounds are changed. Live viewers reconnect and renew
leases while the other recordings upload.

Each verified receipt and accepted manifest is checkpointed independently of
media validation. After foreground completion, validation gets a separate
300-second drain clock with at most 16 concurrent polls. Original targets
remain p95 ≤250 ms, p99 ≤1 s and unexpected 5xx ≤0.1%; a phase miss or failed
validation causes nonzero exit. The report includes source SHA, source mix,
phase timings, foreground/drain durations, receipt/manifest counts and media
states. Raw request samples, checkpoints and summary survive failure under
`target/qualification/live-archive-bench/run-*`. Service logs are local only;
review them for credentials before sharing. Credentials and signed URLs are
excluded from request samples/checkpoints. Temporary keys and fixture volumes
are removed on exit. Stop competing local workloads before running; the
harness never stops another project's containers.

## Reproducible comparisons

Build from a clean checkout. The manual GitHub Actions workflow runs each
configuration on its own Ubuntu VM with the same container limits. Each run
uses a fresh Compose project. The exit handler removes only its own volumes
and synthetic keys. Never point the workload at an external installation.

```sh
gh workflow run archive-scale.yml --ref main -f compare_recovery=true
```

For a separate one, two and four validator matrix on RustFS with the same
two analysis workers throughout, use the following command. The fourth run
turns OCR on with four validators. A PostgreSQL deadlock fails reconciliation,
even if all receipts eventually match.

```sh
gh workflow run archive-scale.yml --ref main -f provider_matrix=true
```

The default matrix runs one, two and four validators. The optional comparison
adds two runs with a disposable RustFS object store, four validators,
two queue workers and one simulated
500 ms screen analysis pause in every session. The organizer policy permits
server OCR in only one run. Compare these two runs to one another. Comparisons to the first three runs
also change storage providers. Both workers share the test storage network
namespace with the server so the worker can use HTTP on loopback. This does
not change transport checks for production. The worker image includes English
Tesseract. Unconfigured speech models still report unavailable. Neither lane
qualifies speech quality or the capacity of a production inference fleet.

To run locally, reserve sufficient disk and memory for the entire Compose
stack and choose unused candidate tags on an isolated Docker engine.

```sh
docker build --label "org.opencontainers.image.revision=$(git rev-parse HEAD)" \
  -t proctoring-ci/server:candidate -f services/server/Dockerfile .
docker build --label "org.opencontainers.image.revision=$(git rev-parse HEAD)" \
  -t proctoring-ci/analysis-worker:candidate -f services/analysis-worker/Dockerfile .
for workers in 1 2 4; do
  MEDIA_VALIDATION_WORKERS="$workers" bash scripts/live-archive-bench/run.sh 5000 50
done
for mode in off on; do
  MEDIA_VALIDATION_WORKERS=4 BENCH_ANALYSIS="$mode" bash scripts/live-archive-bench/run.sh 5000 50
done
```

Inspect raw reports independently with the following commands. Use a new output
directory for each run. Preserve failed runs for comparison.

```sh
gh run download "$RUN_ID" --dir "target/qualification/$RUN_ID"
python3 scripts/live-archive-bench/summarize.py "target/qualification/$RUN_ID"/docker-scale-*/run-*
```

The summary recomputes phase percentiles from raw observations and reconciles
unique synthetic IDs with the checkpoint stream. Each release of a viewer lease
follows a successful reconnect and continued frame reception. The queue CSV
samples the database. Its maximum backlog is a sampled lower bound. The first
sample showing all expected results gives an upper bound on drain time after
the foreground work ended. Playback polling includes its own client cost.
A terminal job, missing result, unexpected recovery window or unresolved queue
fails the comparison. Raw upload timings include only object IDs, source type,
size, epoch and elapsed time. Resource samples cover the Compose services.

Each session represents two one-second media segments per source. Even a
successful run at the full session count cannot establish two hours of
sustained throughput, continuous capture on physical devices or production
object-store capacity. The load test cannot promote a release.
