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
qualification procedure in [`../docs/qualification.md`](../docs/qualification.md)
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

Remove the temporary key directory after the run. Retain reports only when
they contain no secrets or production identifiers; synthetic reports must be
labelled with the server image, chart/database configuration, and run date when
they are added to a qualification record.
