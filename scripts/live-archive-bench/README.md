# Docker fixture recording and live-view check

Use the default manual workflow for the full Docker comparison. It runs
5,000 recordings and 50 viewers with an isolated RustFS object store,
PostgreSQL, Redis, LiveKit and two analysis workers. Each recording uploads
two one-second batches from one display, camera and microphone. Admission
concurrency is 20 and archive concurrency is 16. Live viewers reconnect and
renew leases while the other recordings upload. This measures the Docker
fixture only. It does not qualify sustained production throughput.

```sh
gh workflow run archive-scale.yml --ref main
```

For a short S3Mock smoke test build `proctoring-ci/server:candidate` from
the candidate revision using `services/server/Dockerfile`. Run
`bash scripts/live-archive-bench/run.sh 50 5` from the repository root.
The local script accepts recordings (1–5000) and viewers (1–50, no greater
than recordings). Existing control driver safety bounds are unchanged.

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

The RustFS matrix compares one, two and four validators with two queue
workers. The fourth run enables OCR with four validators. Every session
has one simulated 500 ms screen analysis pause. A PostgreSQL deadlock fails
reconciliation even if receipts match. For a comparison of OCR policies use
the two runs with four validators.

The historical S3Mock matrix remains available. Two three-job series reached
the 120-minute timeout before finishing 30,000 uploads per job. Keep those
results separate from RustFS. The second command includes the S3Mock matrix
and adds the two RustFS policy runs with four validators.

```sh
gh workflow run archive-scale.yml --ref main -f provider_matrix=false
gh workflow run archive-scale.yml --ref main -f compare_recovery=true
```

On RustFS both workers share the test storage network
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
  MEDIA_VALIDATION_WORKERS="$workers" BENCH_ANALYSIS=off bash scripts/live-archive-bench/run.sh 5000 50
done
MEDIA_VALIDATION_WORKERS=4 BENCH_ANALYSIS=on bash scripts/live-archive-bench/run.sh 5000 50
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
