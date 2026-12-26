# Docker database verification

Run `bash scripts/test-postgres.sh` from the repository root. The script starts
PostgreSQL 16 in a disposable Docker container, binds a random loopback port,
and runs both Rust test suites against separate databases. It verifies that
migrations ran, then stops the container. A missing Docker daemon fails the
run. The host needs Docker, OpenSSL and the Rust toolchain. The test script
never starts a host database server or reuses a configured database URL.

# Synthetic control-plane load driver

`synthetic_control_load.py` creates disposable RS256 OIDC credentials, admits
synthetic participant sessions, and sends bounded `capture.heartbeat` events
and evidence registration commands on configurable intervals. Event and
upload-control requests are phase-staggered across their intervals rather than
sent as synchronized bursts. Reports include planned and acknowledged counts,
start skew, observed per-session intervals, and absolute cadence deviation.
Admission, capabilities, events, evidence registration, and durable change-feed
latency are reported separately, with p50, p95, p99, status counts, retry
counts, and unexpected 5xx percentage. Each control API phase is evaluated
independently against the p95, p99, and unexpected-5xx targets. The report
reads each admitted session's capabilities once and verifies scope, policy
version, and all three deadlines against its signed synthetic entitlement.
After event traffic stops, it uses a separate synthetic reviewer grant to
page the durable `/changes` feed and reconcile each admission, per-session
revision, acknowledged event sequence, and final event count. This exercises
the durable control plane but does not replace production database/outbox
reconciliation evidence.

The driver permits either a loopback API target or an explicitly allowlisted
HTTPS staging API hostname. `--allow-staging-target` requires an exact
`--allow-api-host` match. This is an operator safeguard, not a production
qualification. Verify the environment is dedicated and disposable before using
staging mode; never point it at production. The driver never contacts LiveKit.
Without `--media-fixture`, it registers synthetic objects but uploads no media
bytes. The optional bounded fixture mode measures direct object PUT and server
checksum confirmation separately from API control latency. The default run
does not measure capture coverage, full archive throughput, database failover,
or live-media latency. The report marks these omissions and never marks a
capacity gate qualified. Use the full
qualification procedure in [`https://beloai.github.io/proctoring/reference/verification.html`](https://beloai.github.io/proctoring/reference/verification.html)
and independently reconcile server metrics and durable event cursors.

## Run against a disposable local server

Start from a fresh temporary directory. The generated private key is synthetic
test material; never reuse it for any real issuer.

```sh
KEY_DIR="$(mktemp -d)"
python3 scripts/synthetic_control_load.py prepare --key-dir "$KEY_DIR"
python3 scripts/synthetic_control_load.py serve-jwks --key-dir "$KEY_DIR"
```

In another terminal, start an isolated server and test database with:

```sh
OIDC_ISSUER=http://127.0.0.1:8765 \
OIDC_JWKS_URL=http://127.0.0.1:8765/jwks \
OIDC_AUDIENCE=proctoring-synthetic \
OIDC_ALLOWED_ALGORITHMS=RS256 \
cargo run -p proctoring-server
```

Provide the normal local PostgreSQL, S3-compatible storage, LiveKit, and
credential-pepper settings required by the server. Use isolated resources and
synthetic participant data only. Then run a small smoke exercise:

```sh
python3 scripts/synthetic_control_load.py run \
  --key-dir "$KEY_DIR" \
  --base-url http://127.0.0.1:8080 \
  --allow-local-target \
  --sessions 10 \
  --duration-seconds 60 \
  --interval-seconds 30 \
  --upload-control-interval-seconds 30 \
  --report /tmp/proctoring-load-report.json
```

For a dedicated disposable staging deployment, use HTTPS and explicitly
allowlist its exact API hostname:

```sh
python3 scripts/synthetic_control_load.py run \
  --key-dir "$KEY_DIR" \
  --base-url https://proctoring-qualification.example.test \
  --allow-staging-target \
  --allow-api-host proctoring-qualification.example.test \
  --sessions 100 \
  --duration-seconds 300
```

The server's OIDC issuer, audience, and JWKS configuration must match the
synthetic issuer used by the runner. Make the public synthetic JWKS available
to the server through an isolated test-only endpoint; the private signing key
must remain local to the runner. Use test-only database and object-store
credentials. This runner does not perform a staging run during implementation.

This exercises `POST /v1/sessions/{id}/evidence` for each session at the
configured upload-control cadence. Registration-only synthetic objects remain
unverified and create pending metadata, so use a disposable database/storage
namespace and allow retention cleanup after the run.

To check a sanitized, locally prepared MP4 fixture, add:

```sh
--media-fixture /path/to/sanitized-short-clip.mp4 \
--media-content-type video/mp4 \
--allow-media-upload
```

The driver uploads it once per selected synthetic
session (one by default), checks the server's verified receipt, and measures
bytes and transfer time separately. Fixtures are capped at 8 MiB each and 64
MiB total. A loopback signed-storage URL is allowed; any other storage hostname
must be explicitly named with `--allow-storage-host exact.example`. Remote
storage hosts require HTTPS and redirects are rejected. The report omits the
fixture path, bytes, digest, signed URL, and credentials. It records the
completion endpoint separately because that call includes provider-side
checksum confirmation. A tiny MP4 receipt check does not qualify 30-second
segments, multipart behavior, media decoding, or full archive throughput.

Increase sessions and duration only after confirming that the database and
server are isolated, disposable, and sized for the requested run. The tool
caps runs at 2,000 synthetic sessions, 256 client workers, and one million
planned event, upload-control, and bounded fixture API calls combined. Duration must be positive; timeouts must be finite and
positive. Report output must target a new file in an existing directory and is
capped at 64 KiB. A two-hour, 1,500-session metadata run can be invoked
with `--sessions 1500 --duration-seconds 7200`; it remains only a control API
sample and cannot satisfy the full media/live-view capacity gate.

For a 5,000-session control-plane rehearsal, run five generators with
`--sessions 1000 --duration-seconds 7260` against the same isolated staging
deployment. Use synchronized host clocks and pass the same future Unix time
with `--start-at-unix`. Start the generators early enough for all admissions
to finish before that time. Each generator writes its own report with its
observed start and dispatch deadline. Verify that the five intervals overlap
for at least 7,200 seconds and account for the full session count. Evaluate
each generator against the thresholds and use
server request histograms for aggregate percentiles.

Remove the temporary key directory after the run. Retain reports only when
they contain no secrets or production identifiers; synthetic reports must be
labelled with the server image, chart/database configuration, and run date when
they are added to a qualification record.

The nightly check uses the `control-load` service in
`scripts/fmp4_linux_e2e_compose.yml`. Prepare disposable keys in
`FMP4_E2E_KEY_DIR`, create `FMP4_E2E_REPORT_DIR`, and point
`FMP4_E2E_REPO` at this checkout. Start the Compose API, PostgreSQL,
S3Mock, and OIDC services and wait for the API to be ready. Then run
`docker compose -f scripts/fmp4_linux_e2e_compose.yml run --rm -T control-load`.
The load generator shares the API container's network namespace, maintains
the loopback target restriction, and writes `synthetic-api-load.json` to the
report directory. Use the report's phase and reconciliation results to judge
the run. For local comparisons, record which other workloads share the Docker
VM. CPU, memory, and I/O pressure can affect both API latency and the driver's
dispatch timing.

# Native speech-overlap test

To exercise native speech-overlap inference with a deterministic graph, run
`scripts/models/build_overlap_test_graph.py` in an isolated Python environment with `onnx`
installed. Configure the resulting file and its SHA-256 as the model, and a
native ONNX Runtime library and its SHA-256 as the runtime. Use the
`overlap-probability-20ms-v1` contract, then run
`cargo test --locked -p proctoring-analysis-runtime --features native-speech-onnx native_onnx_contract_runs_synthetic_waveform -- --ignored`.
The fixture uses mean absolute amplitude to exercise native tensor execution,
timeline mapping, and interval merging. Detector accuracy requires labeled
audio and an approved model.

# Linux fMP4 API, storage, and validation E2E

`fmp4_linux_e2e.py` starts the repository server with disposable PostgreSQL,
Adobe S3Mock, and a synthetic OIDC JWKS endpoint using
`fmp4_linux_e2e_compose.yml`. It admits one synthetic session, uploads the
repository's real video and audio fMP4 parser fixtures twice each through the
server-issued S3 URLs, confirms provider checksums, completes the manifest,
and waits for the server's media validator and reviewer playback API to report
all four objects valid.
It then launches Chromium inside the same Compose network, mounts the React
review workspace with those authorized playback URLs and the server's durable
coverage gap, plays the real video fixture, and saves and reads back an
interval note through the reviewer API. The runner image builds the SDK and
uses the system Chromium package; no host browser or remote test service is
needed.

Run on Linux with Docker Compose v2 and Python 3:

```sh
python3 scripts/fmp4_linux_e2e.py --output-dir artifacts/fmp4-linux-e2e
```

The wrapper creates a temporary synthetic RSA key, builds and starts the stack,
runs the client inside its private Compose network, copies JSON artifacts, and
removes the containers and temporary volumes. It never points at an externally
configured service. `fmp4-linux-e2e.json` reports the API/storage/validation
integration result; `fmp4-qualification-report.json` and
`fmp4-e2e-run.json` retain the separate qualification reconciliation. A passing
integration run is expected to have a **failing** qualification report because
the fixture runner does not perform live capture, a five-minute run, an empty
queue start, or a measured upload-headroom trial. It does not launch the Linux
desktop client or use camera, microphone, or display devices.

The reusable workflow `.github/workflows/fmp4-linux-e2e.yml` is called by the
CI aggregator on pull requests; it also runs nightly and by manual dispatch.
Its artifacts contain synthetic IDs and fixture digests only, not credentials
or signed URLs.

The narrow local harness tests are:

```sh
python3 -m unittest scripts/test_fmp4_qualification_report.py scripts/test_fmp4_linux_e2e.py
```

## Linux LiveKit lease and recording-continuity E2E

Run the isolated LiveKit/Redis, PostgreSQL, S3Mock, and server stack with:

```sh
python3 scripts/live_view_linux_e2e.py --output-dir artifacts/live-view-linux-e2e
```

The harness starts the Rust virtual capture client against an admitted session,
acquires server-issued viewer and publisher leases, publishes deterministic
in-memory RGB frames, and requires the subscriber to decode a frame. It then
revokes screen-share consent and requires LiveKit to evict the publisher within
10 seconds while the virtual capture run is still active. The final report
checks the recording's source-derived segment receipts and completed manifest.
The run uses no physical camera, microphone, or display devices. It writes
`live-view-linux-e2e.json` and the virtual capture JSON/XML reports to the
output directory. The standalone reusable workflow is
`.github/workflows/live-view-linux-e2e.yml`.

The extended CI load driver runs in the server's Docker network namespace
through `control-load`, with the same 50 sessions, 64 workers and five-minute
workload. Its raw reports also retain `server-metrics.prom`, allowing client
latency to be compared with handler latency without changing the thresholds.
