# Release verification

The v0.1.4 release manifest records `virtualized-ci-only` qualification. In hosted CI, the toolkit installs and runs with virtual sources on Windows x64, Linux x64, and Apple Silicon macOS. Evaluate each physical capture device and the permissions on its intended operating system before a rollout.

The physical-device, production-capacity, and final-deployer-pilot checks below
are required before production rollout; they are not completed results in the
published manifest. A successful Helm install, `/readyz` response, or virtual
source run does not satisfy these checks.

## Rust dependency advisory scan

CI audits both committed API lockfiles with RustSec `cargo-audit`. The current
scans have no vulnerability findings. They report `chrono 0.4.45` as
unmaintained (RUSTSEC-2026-0543); RustSec lists no fixed release. This remains a
visible maintenance warning and should be reassessed when a maintained release
or compatible replacement is available.

| Check | What to inspect |
| --- | --- |
| Published installer | OS and architecture, SHA-256, source commit, and build workflow from the [release manifest](downloads.md). |
| Recording and upload | Virtual-source report with source coverage, server-confirmed receipts, and a matching manifest. |
| Deployment | Helm install and migrations with a least-privilege runtime DB login, readiness, and a rehearsed upgrade and restore. |
| Unsigned package qualification | Physical capture on Windows x64, Intel and Apple Silicon macOS, and Linux X11 and Wayland. Record sign-in, permissions, device changes, sleep, disk pressure, upload recovery, and manifest and receipt reconciliation. |
| Production capacity | Sustain 5,000 concurrent recordings for two hours using one display, camera, and microphone per session, with 50 of those sessions viewed live. Retain control API latency and error rates, provider upload and checksum evidence, manifest and receipt reconciliation, reconnect results, and validation and analysis queue drain times. |
| Final deployer pilot | Record final installer hashes alongside the unsigned package provenance. Verify clean install, signed update acceptance and rejection, and a schema-compatible rollback using the exact artifacts intended for rollout. |

The five screenshots show one synthetic session from the Ubuntu 22.04 desktop
and Chromium in [installed-app run 47550544298](https://github.com/BelOAI/proctoring/actions/runs/47550544298).
The v0.1.4 desktop qualification build came from commit
`1768155e8456a0e9ecd57078964ca9781247355c`. The test used Hydra PKCE,
disposable PostgreSQL and S3Mock, and generated display, camera, and audio
fixtures. The reviewer played signed evidence and saved a note. The API
returned HTTP 403 for a different session and a different collection.

For additional qualification, use the [fMP4 report reconciler](https://github.com/BelOAI/proctoring/blob/main/scripts/fmp4_qualification_report.py), [bounded control-plane driver](https://github.com/BelOAI/proctoring/blob/main/scripts/synthetic_control_load.py), and [LiveKit qualifier](https://github.com/BelOAI/proctoring/tree/main/tools/live-view-qualifier) on explicitly configured test infrastructure. Retain the revision, chart and app versions, environment, and report with each result.
