# Qualification matrix

Release artifacts record `qualification_scope: virtualized-ci-only`. Hosted
runner installer smoke starts and CI checks establish build and packaging
evidence only. They do not qualify physical-device capture, signing,
notarization, production parity, or operational readiness.

The required virtual-source client job exercises a deterministic four-display,
camera, microphone, and system-audio fixture on Windows x64, Apple Silicon
macOS, and Linux x64. It encodes and decodes each fMP4 window, reopens the same
SQLite profile for recovery, uploads through the bounded client queue to a
strict local HTTP/object-store fixture, and reconciles every object receipt and
the final manifest. The client report and JUnit output are retained with the
Actions run. The nightly workflow repeats five minutes at 30-second windows and
keeps API-load and no-model-worker reports separate.

A passing `proctoring-ci` therefore means **CI-qualified for virtualized
sources** only. It does not assert camera/microphone permissions, driver or
hardware behavior, capture from physical displays, R2 or LiveKit performance,
or production-session readiness. Those remain separate qualification gates.

The repository baseline is an implementation starting point, not evidence of
production readiness. Mark a gate `qualified` only with a dated run, artifact
version, environment and retained report. Never infer archive capacity from
bounded media samples.

## Hydra desktop demo bench

The installed desktop journey uses a real Hydra authorization-code flow with
PKCE and the current Proctoring server. Browser sign-in uses a disposable
identity in the `proctoring-bench` namespace. The evidence backend is S3Mock.
The display, camera, and microphone inputs are deterministic fixtures in the
qualification build. The participant UI, native admission, journal, uploader,
and submission receipt use their normal paths.

For a standalone rehearsal, use Docker, KinD, Google Chrome, FFmpeg, and the
[desktop build prerequisites](../desktop/README.md#build-and-install). Run
from the repository root with an explicit disposable KinD context.

```sh
npm ci --prefix desktop
python3 scripts/demo-bench/bench.py --context kind-proctoring-bench run \
  --build-app --report /tmp/proctoring-demo-report
```

The bench creates the cluster if needed, deploys separate test infrastructure,
and forwards public ports while the test runs. Use
`--app /path/to/installed/executable` to rerun an existing bench-configured
qualification build. This bench uses its own test manifests. The
[Helm smoke workflow](../.github/workflows/chart-k8s-smoke.yml) covers the
packaged chart separately.

Linux CI runs the same deployment and test commands with
`--context kind-proctoring-ci`, its already-built API image, a disposable
PostgreSQL instance, and the Linux credential service. It retains pod readiness,
screenshots, and two session reports with pre-Stop receipts, Stop timing, and
the reconciled server and local manifests. The journey passes when both
sessions submit and the API validates every recorded object.

| Gate | Required evidence | Current state |
| --- | --- | --- |
| Native feasibility | Packaged minimum-OS builds: multisource capture, system audio, gaze, on-demand live publishing, restart recovery | Not qualified |
| Virtual-source CI | Required Actions matrix completes source-derived fMP4, decode, SQLite recovery, confirmed upload, gaps, playback mapping and manifest reconciliation on all three runner OS families | Fixture matrix passed on GitHub Actions at `d4949f0`; installed-app and extended qualification require their own green Actions evidence |
| Client parity | OS matrix including four displays, permission denial, device changes, sleep/resume, disk pressure, crashes, corrupt media, expired URLs and interrupted transfers | Not qualified |
| Authorization | Wrong issuer/audience, disallowed algorithm, expired token, forged claim, scope escalation, unauthorized reference and revocation are rejected | Not qualified |
| Outage tolerance | Admitted recording completes and uploads through an OIDC or host application outage until the upload deadline | Not qualified |
| Durability | Lost response, duplicate command, process/replica restart, DB failover and interrupted multipart completion preserve acknowledged state and confirmed evidence | Not qualified |
| Capacity | 1,500 sessions for two hours and 50 live viewers, plus a separate 2,000-session headroom run | Not qualified |
| Latency | API p95 ≤250 ms, p99 ≤1 s, unexpected 5xx <0.1%, measured separately from storage/live media | Not qualified |
| Operations | Clean install, schema upgrade, backup/restore, rolling deploy, rollback boundaries and required metrics | Not qualified; Rust CI applies every embedded SQLx migration to disposable PostgreSQL and checks selected schema invariants. This is migration smoke coverage only; it does not qualify backup/restore, database failover, rolling deployment, rollback, or operational metrics. |

The repository has synthetic fMP4 tests for each writer, strict shared
container checks, and fixture tests for interrupted video-prefix recovery on
macOS, Windows, and Linux. These tests do not qualify restart behavior on
packaged devices. Windows target compilation does not exercise Media
Foundation on a Windows machine. Linux cross-checks from macOS cannot
qualify the Wayland or X11 encoder. Use signed, installed clients and
physical devices for the matrix.

The coefficient-only gaze calibration API is reusable, but the current client
reports the MediaPipe backend unavailable, hides the calibration action, and
rejects calibration-start commands. A native runtime, pinned model and approved
landmark-to-feature contract are still required. The ONNX Runtime speech-overlap
loader can inspect a configured model, but inference requires the pinned
export's tensor contract and quality report. Native OCR and face evaluation
also require the packaged libraries and approved model data.

Use independent reconciliation for event cursors, manifests, checksums and
receipts. Report control-plane request cadence, storage throughput/provider
behavior, live-media latency and capture coverage separately. Use realistic
event cadence and bounded real media in load runs; extrapolations must be
labelled as such.

For R2, qualify single-PUT full-object SHA-256 and multipart part-MD5/ETag as
separate receipt paths. A multipart receipt intentionally labels the full-file
SHA-256 as client-declared; do not treat the composite ETag as a full-object
SHA-256. See [evidence integrity](evidence-integrity.md).

[`scripts/synthetic_control_load.py`](../scripts/README.md) provides a
synthetic capacity driver for loopback or an explicitly allowlisted HTTPS
staging hostname. It exercises authenticated admission, capabilities reads,
staggered event and evidence-registration cadence, and durable outbox
reconciliation. Optional operator-supplied media fixtures are bounded to 8 MiB
per upload and 64 MiB total; the report separates control API latency from
direct PUT and provider checksum-confirmation results. The driver never
exercises LiveKit, does not claim media validation, and cannot qualify full
archive throughput or the capacity gate. Preserve a full qualification report
with dated server/chart versions, infrastructure sizing, reconciliation
results, and separate storage and live-view measurements.

[`tools/live-view-qualifier`](../tools/live-view-qualifier/README.md) separately
measures reviewer lease API latency, LiveKit connection, decoded first-frame
delivery, lease renewal, reconnect, and confirmed release for up to 50 distinct
sessions. Staging runs require HTTPS/WSS targets and exact API/LiveKit hostname
allowlists; JWTs are supplied through the environment or a protected file, not
command-line arguments. A successful harness run is evidence for that specific
live-view configuration only. It does not qualify the 1,500-session control
plane, storage throughput, database failover, or production readiness; retain
its report with the exact server, chart, LiveKit, and infrastructure versions.

[`docs/qualification/fmp4-capture.md`](qualification/fmp4-capture.md) describes
a local export reconciliation harness for per-source fMP4 window
acknowledgements, storage receipts before capture stop, media-validation state,
and manifest matching. It checks supplied records only; it is not a media
parser or a production qualification by itself.

