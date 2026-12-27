# Local Docker archive and live checks

Use a clean checkout, Python 3.11+, OpenSSL and Docker Compose with
`!override` support on an isolated engine. Reserve the candidate tags below.
No GitHub access or token is needed. Run from the repository root.

```sh
python3 scripts/live-archive-bench/local.py build
python3 scripts/live-archive-bench/local.py
```

The default and the extended CI smoke test use **four recordings, one
viewer and three 30-second batches** with RustFS, Docker PostgreSQL,
Redis, LiveKit, four validators and four analysis workers. A successful
run checks 36 objects, four manifests, OCR, reconnect and renewal. Keep
the host clock synchronized. Use Ctrl+C for cleanup. Each invocation
uses a new directory and Compose project. Never reuse an attempt.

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

For two one-second batches per source use the following explicit commands.
Each matrix lane uses 5,000 sessions and 50 viewers. Large profiles are
disabled in GitHub Actions. Allow ample local RAM and disk.

```sh
BENCH_ANALYSIS=off bash scripts/live-archive-bench/run.sh 50 5
python3 scripts/live-archive-bench/local.py matrix
python3 scripts/live-archive-bench/summarize.py target/qualification/live-archive-bench/run-EXAMPLE
```

The RustFS matrix compares one, two and four validators with two queue
workers. The fourth run enables OCR with four validators. Every session
has one simulated 500 ms screen analysis pause. A PostgreSQL deadlock fails
reconciliation even if receipts match. For a comparison of OCR policies use
the two runs with four validators.

On RustFS both workers share the test storage network
namespace with the server so the worker can use HTTP on loopback. This does
not change transport checks for production. The worker image includes English
Tesseract. Unconfigured speech models still report unavailable. Neither lane
qualifies speech quality or the capacity of a production inference fleet.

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

Use a trusted, empty, shared path with atomic rename and synchronized UTC
clocks. Build once. Transfer the same image archive to every Docker host
of the same architecture and check out the identical clean revision.
Run the pilot on two hosts first. Only choose `full` explicitly on 16 hosts.
Use a new path per attempt. Example for the pilot:

```sh
docker save -o /shared/images.tar proctoring-ci/server:candidate proctoring-ci/analysis-worker:candidate proctoring-qualification/live-smoke:local
# On each additional host
docker load -i /shared/images.tar
# Once on the coordinator
python3 scripts/live-archive-bench/local.py init pilot /shared/pilot-01
# Concurrently on each host, with its own index 0..1 (0..15 for full)
python3 scripts/live-archive-bench/local.py run /shared/pilot-01 "$INDEX"
# Once after every host has succeeded
python3 scripts/live-archive-bench/local.py finish /shared/pilot-01
```

The shared directory contains only the attempt manifest, readiness and
timing records and reconciled summaries. Keep each host's raw reports.
An incomplete set times out after 20 minutes before start. A failure
marker cancels peers. After a hard kill, remove only the affected Compose
project and its client container, then delete the synthetic keys under
its run directory. Never combine results from separate attempts.

The pilot uses two partitions of 313 sessions and four viewers for 90
seconds. The full profile uses 16 independent, private Compose networks.
Eight handle 313 recordings each and eight handle 312. Two have four
viewers and fourteen have three. All share a revision, image set and UTC
epoch. Each partition has its own API, disposable Docker PostgreSQL 16,
RustFS bucket, Redis, LiveKit, four media validators and four analysis
workers with English OCR. PostgreSQL uses tmpfs. No ports are published.

Each runner admits every participant and waits for actual decoded LiveKit
frames before advertising readiness. Host zero waits for all markers and sets the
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

## Paired archive replay

On macOS or Linux install the workspace build prerequisites, ffmpeg,
ffprobe, OpenSSL and Docker. Use a fresh no-model environment. Build each
checkout with the same flags. Keep the old binaries in a separate directory.
Use the same copy of this driver on both builds. Alternate order across
three pairs and run the first warm-up separately.

```sh
cargo build --locked --workspace
python3 scripts/live-archive-bench/compare.py target/debug "$(git rev-parse HEAD)" target/sample.json --segments 240 --ocr
```

The default is 20 segments each of microphone and screen for two recordings.
240 replays two hours of fragments per source without waiting two hours.
Omit --ocr to compare with recovery disabled. The worker starts after
validation and review. Report timings separately for requests and the
worker drain. CPU is user plus system time of one local worker. SQL counts
are pg_stat_statements calls referencing evidence_objects during 40 window
and 40 playlist reads. Times include localhost transport. Outputs record
input and binary digests, not credentials. This comparison does not test
inference accuracy, live capture or cloud throughput.

Optional comparison modes can be combined.

* `--meter` sends the fixture's small uploads and downloads through a
  loopback HTTP meter scoped to the Docker store. Each sample records
  method, status, time and byte counts. It rejects bodies above 1 MiB.
  Compare metered runs only to other metered runs.
* `--interrupt --segments 30` kills the local queue worker after at least
  eight transcripts, expires its test lease, starts another worker and
  requires a single retry and unique intervals in both result tables.
* `--synthetic-overlap` expects the frame-mean test graph and pinned
  runtime from the [native contract test](../README.md). Both jobs must
  report the expected result on every microphone interval. This is a
  test graph, unsuitable for evaluating speech detection quality.

The driver enables `PROCTORING_ANALYSIS_TIMINGS=1` for local workers.
Each job emits one aggregate JSON line to stderr with phase counts and
elapsed microseconds. It excludes identification and content. Report
queue age at worker launch separately from processing time. Earlier
worker versions do not emit these samples. Changing the native ONNX
Runtime library or its pin requires restarting a running worker.
