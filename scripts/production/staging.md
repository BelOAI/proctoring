# Hosted recording and live-view check

The `qualification-staging` environment runs a small functional check on a
disposable Linux runner in GitHub Actions. It needs no cluster, external lab
URL, lab token or capacity report. Release approval makes no claim about
production throughput.

## What runs

1. On `start`, the protected job records the candidate fingerprint, server
   source revision, profile `github-actions-functional-v1`, workflow revision
   and verifier policy. No lab call is made.
2. On `collect`, [hosted_smoke.py](hosted_smoke.py) pulls the exact server
   and analysis worker images by digest. Their revision labels must match
   the server publication, which may be newer than the desktop release.
   The trusted checkout supplies the [test harness](../live-archive-bench/README.md).
3. The runner creates disposable services and synthetic accounts. Four
   sessions send display, camera and microphone segments every 30 seconds
   for 90 seconds while one viewer decodes frames, renews and reconnects.
   The harness checks the receipts, database manifests, live frames and
   analysis results before it tears down the services.
4. The validator binds the result to the original request. The approval job
   checks the exact collection attempt, job timestamps and staging artifact
   digest through the GitHub API. The signed `fra1-production-v3` approval
   includes the sanitized result so the offline verifier can check it again.

## Reading the result

Inspect `staging.json` in the `qualification-staging-RUN-ATTEMPT` artifact
from collection. Its `smoke` field contains the source revision, workload,
per-phase request counts and latencies, viewer statistics and queue results.
See [staging.py](staging.py) and the [fixture](../test_production_measurements.py)
for the complete format.

- All 36 objects must be verified and valid. Four manifests and four OCR
  jobs must complete. Pending work, failed work, dead letters and database
  deadlocks block the check.
- The viewer must decode frames and have a maximum gap of 15 seconds or less.
- Each control phase must meet p95 ≤250 ms, p99 ≤1 second and unexpected
  server errors ≤0.1%. Validation must drain within 300 seconds.
- The measurement interval must fall inside the collection job. A previous
  run, a different image revision or an incomplete report cannot qualify.

The standalone readiness probe uses test images. Only collection of the
published candidate contributes evidence for approval. Separate CI checks
exercise recovery, failover and interrupted uploads.
