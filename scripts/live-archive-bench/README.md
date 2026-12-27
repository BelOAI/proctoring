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

## Two-hour coordinated soak

Dispatch the pilot first and inspect its summary. Dispatch the full profile
only when sixteen hosted Ubuntu runners can start within the same twenty
minutes. Rerun the entire workflow after an interruption. Combining shards
from different attempts fails verification.

```sh
gh workflow run archive-soak.yml --ref main -f full=false
gh workflow run archive-soak.yml --ref main -f full=true
```

The pilot uses two partitions of 313 sessions and four viewers for 90
seconds. The full profile uses 16 independent, private Compose networks.
Eight handle 313 recordings each and eight handle 312. Two have four
viewers and fourteen have three. All share a revision, image set and UTC
epoch. Each partition has its own API, disposable Docker PostgreSQL 16,
RustFS bucket, Redis, LiveKit, four media validators and four analysis
workers with English OCR. PostgreSQL uses tmpfs. No ports are published.
The GitHub token stays on the host for the artifact barrier.

Each runner admits every participant and waits for actual decoded LiveKit
frames before advertising readiness. The last ready artifact sets the
common start 90 seconds later. Each live subscription must span the
window, renew, reconnect and keep decoding with gaps no longer than 15
seconds. Each participant closes 240 real-time 30-second intervals in the
full profile. The generator replays three small synthetic fMP4 files per
interval with distinct object IDs. Upload offsets spread writes across
the next 30 seconds. All 3,600,000 uploads use signed PUTs, receipts
and server media validation. One 500 ms screen recovery window per
participant exercises the real OCR queue. No speech model is provisioned.

Each shard retains raw API and PUT timings, receipt IDs, resource and queue
samples and database reconciliation. Compare the manifest ID and SHA-256
of the sorted object IDs for every session. The database must have exactly
one verified, valid fragment per source and index with the expected
interval and size. Validation must drain within 300 seconds. Report the
observed time until the last analysis job completes separately. Every
shard must pass the existing per-phase latency and error thresholds.
The summary checks clocks, membership and totals without averaging
percentiles. Credentials, service logs and media stay off the artifact list.

This measures partitioned capacity at the reported bitrates. There is no
shared collection cursor, common object store, multi-node LiveKit routing,
production ingress, high-bitrate desktop capture or physical-device
measurement. Reproduce the workload on the intended deployment before
claiming its capacity.
