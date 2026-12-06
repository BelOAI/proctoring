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
