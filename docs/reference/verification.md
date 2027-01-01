# Release verification

**Evaluation.** Passing the required hosted checks allows publication of an unsigned evaluation prerelease. The [v0.1.7 prerelease](https://github.com/BelOAI/proctoring/releases/tag/v0.1.7) records `virtualized-ci-only` qualification. Check the reports for each new candidate separately.

**Production.** Follow the [protected qualification workflow](https://github.com/BelOAI/proctoring/blob/main/scripts/production/README.md) for physical workstations, shared staging, enabled models and the final signed installer pilot. An accepted request leaves the checks pending. Collect the completed reports for the same candidate and obtain a signed, time-limited approval before [FRA1 migration or deployment](../operate/deploy-with-helm.md#beloai-production-on-fra1). Missing lab access or incomplete evidence leaves production unverified.

The required `proctoring-ci` check on `main` applies to administrators.
It includes an offline rehearsal with a real Helm package, disposable approval
keys and simulated cluster operations. The [readiness inventory](https://github.com/BelOAI/proctoring/actions/workflows/production-readiness.yml)
reports missing production prerequisites separately. A green inventory run
means it completed the inspection. Read the per-control results in its summary
and artifacts before planning a rollout.

## What runs on hosted desktops

The installed recording tests use instrumented Tauri builds with virtual sources and an embedded WebDriver. The matrix covers Windows x64, Apple Silicon and Intel Macs, and Ubuntu 22.04 x64. Each app records four displays, a camera, a microphone and system audio. Check the manifest, playback and nine injected failure scenarios on every platform.

| Run | Recording duration | Segment duration | Expected receipts per platform |
| --- | --- | --- | --- |
| Pull request or ordinary push | 30 seconds | 5 seconds | 42 |
| Nightly or extended CI | 5 minutes | 30 seconds | 70 |

Ubuntu uses an isolated API, PostgreSQL and S3Mock. Windows and macOS use an in-process API fixture. The extended Ubuntu scenario also interrupts an upload, reopens the installed app and checks playback and review after recovery.

Separate checks use the candidate test packages. They exercise the Windows installer and portable ZIP, mount both macOS DMGs, extract DEB and RPM payloads and launch the portable Linux archive containing the matching AppImage. Each provisioned client must accept its own configuration digest and reject the other profile. The startup probe exits before sign-in and device capture. Ubuntu 22.04 and 24.04 also cold-start their matching test DEBs on clean runners.

The candidate CI workflow also runs native Windows Media Foundation encoding tests and macOS Swift capture tests with synthetic media. The macOS job requires actual video, audio and interrupted display output. These checks do not exercise physical devices or OS permission prompts.

The upgrade job builds the v0.1.7 server and worker from commit `08f371d`. It interrupts an upload, upgrades the API, retries analysis with the prior worker and reopens the restored database with the prior runtime. Check the job result for the exact candidate commit before relying on that rollback path.

The fMP4 report checks that captured ranges match the union of recorded objects and that gaps are explicit. Include the original manifest request's `final_event_sequence` to compare the canonical digest with the receipt. Older exports without that field only compare the two reported hashes. The Linux API integration checks the digest independently from the request on every ordinary run.

## Read the candidate evidence

For desktop releases and changes affecting clients, use the push and manually dispatched extended CI runs for the same commit on `main`. Match each installed app report to the repository, commit, run, attempt, runner, architecture and profile. Missing reports, skipped required jobs and stale attempts block publication. A limited set of isolated server or deployment changes can use the narrower [server evidence policy](https://github.com/BelOAI/proctoring/blob/main/scripts/release_ci_evidence.py).

| Check | Evidence and limits |
| --- | --- |
| Progressive upload | The `progressive-upload` artifact includes `progressive-report.json` and `disrupted-report.json` with matching run files. Each five-minute session produces ten 30-second FFmpeg segments for each of three sources. Verify 30 receipts covering the display, camera and microphone. Check the manifest, hashes and decoding of downloaded media, and that the queue drained. The clean run requires serial throughput at least twice the aggregate media bitrate. |
| Network interruption | The second client limits PUTs to 2 MiB/s. Docker disconnects its adapter while the first client stays online. Check three failed registration attempts and six segments captured offline during two windows. All six must receive confirmation before capture stops. These are synthetic streams on a disposable container network. |
| Offline transfer | Two unprivileged accounts queue separate recordings in a VM without a network adapter. The control service must deny recording before graphical login. After a cold boot the packaged systemd service returns stable verified receipts and clears its stored credentials and media. The test checks account isolation, rejection of expired logins and recovery with renewed synthetic credentials. The host submits both manifests and checks PostgreSQL and S3Mock independently. Graphical login still needs a workstation. |
| Installation and update | Windows tests use a standard account to exercise NSIS and a relocated portable ZIP. The Linux updater test uses disposable keys and checks relaunch and pending recording recovery. Test the final installer, signed feed, OS trust prompts and rollback on the deployment machines. |
| Native analysis | Separate jobs supply a C gaze adapter, a synthetic ONNX graph and a Tesseract frame. Each Rust test must execute exactly once. Production models still require their own quality and resource checks. |
| Fault recovery | The disposable recovery job replaces an API replica and promotes a PostgreSQL standby during uploads, checks change cursor continuity, interrupts a worker and restores multiple sessions. A missing object must invalidate the restore. Measure production failover separately in the approved staging environment. |

## Repeatable readiness checks

Run `bash scripts/test-postgres.sh` to provision two disposable databases in
Docker and check migration counts for the server and entitlement service.
After `cargo build --workspace --locked`, run `python3 scripts/recovery_e2e.py`
with the Tesseract English data and shared library installed. This test restores
a logical backup to a second Docker PostgreSQL instance, switches the API to a
separate fixture object store, hashes the recovered bytes, replays receipts and
the manifest and verifies scoped OCR and revocation. Repeat with
`PROCTORING_TEST_RUSTFS=1 python3 scripts/recovery_e2e.py` to exercise a
disposable S3-compatible store as the backup source. Both runs cover a
quiescent backup of one session. A live production failover and version rollback still
need separate evidence.

The [Docker scale comparison](https://github.com/BelOAI/proctoring/tree/main/scripts/live-archive-bench)
measures the foreground API, live frame delivery, reconnects and queue drain.
The default uses four sessions and one viewer for 90 seconds. Larger profiles
are explicit local commands. The matrix uses two one-second batches per source.
Keep its results separate from
the sustained test, which requires 7,200 seconds of overlapping capture with
a real object store, validation and analysis enabled. At 30 seconds per
fragment that is at least 3,600,000 objects. Report p95 at most 250 ms, p99
at most 1 s and unexpected 5xx at most 0.1% for control requests. Preserve the
raw samples, reconcile every receipt and manifest and report both queues.

For the four-hour physical client test use four CPU cores, 8 GiB RAM, two
1080p displays, a camera and a microphone. Aggregate all client processes.
Keep RSS at most 512 MiB and p95 CPU at most 10% of machine capacity across
60-second windows. Record live publishing and final processing separately.
Enable eligible detectors when resources permit. Continuous detector uptime
is optional. Verify immediate suspension under pressure and automatic staged
recovery. Check drift within 100 ms, then repeat with four displays and
system audio for two hours and verify p95 drift within 150 ms.

## Merge and release checks

Open a pull request against the current `main` branch. Wait for GitHub to
show the required `proctoring-ci` check from GitHub Actions on the pull
request. If the base changes, update the branch and check the new revision.
Use the normal merge action. Stop if it requires an override.

A manually dispatched workflow is useful for diagnosis.
[GitHub excludes manual runs from required PR checks](https://docs.github.com/en/pull-requests/how-tos/merge-and-close-pull-requests/troubleshooting-required-status-checks#checks-from-some-workflow-jobs-are-not-evaluated).
After merging, verify the automatic push run and run extended CI on the
same `main` revision before publication. The release verifier checks both.

## Service image scans

The `dependency-qualification` artifact contains the full Trivy JSON for
each runtime and a combined `report.json`. Check each image's OS, package
count, runtime libraries and image ID. The high and critical totals count
package findings. The combined ID list counts each advisory once across
all three images. Compare IDs across **all** severities when changing
distributions. Different vendor feeds can classify the same issue differently.

The scanner rejects missing OS inventories, missing service libraries and
high or critical findings with a published fix. Inspect remaining findings
before rollout. Update the base image digests deliberately, rebuild all
three images and rerun the scans. The media smoke tests exercise the
packaged MP4 probe, dynamic FFmpeg libraries, audio decoding, Tesseract
library and English language data without network access. Production
accuracy still requires separate labelled examples.

## Rust dependency advisory scan

CI runs RustSec `cargo-audit` on the workspace, entitlement service, Tauri
desktop, Linux and Windows capture crates and live viewer qualifier.
Review the results for the exact candidate before release. Both
services now use `time` for PostgreSQL timestamps and UTC deadlines. The
wire format still uses Unix seconds for deadlines and milliseconds for
consent receipts.

The desktop and live viewer use [three pinned library patches](https://github.com/BelOAI/proctoring/tree/main/desktop/native/vendor/realtime)
to replace [unmaintained chrono](https://rustsec.org/advisories/RUSTSEC-2026-0543.html)
with `time`. CI checks both dependency graphs, verifies the upstream sources
and tests text and binary stream timestamps against legacy JSON and protobuf
fixtures. Review the `livekit-source-diff` artifact when updating the SDK.
RustSec also checks the original registry identities of the patched libraries.
Retire each patch once the maintained upstream version passes these checks.

The desktop uses the session bus for single-instance handoff on Linux.
Review the [adapted platform handlers](https://github.com/BelOAI/proctoring/tree/main/desktop/src-tauri/src/single_instance)
against upstream Tauri security updates. Reconsider the upstream plugin
when it can resolve maintained D-Bus dependencies. The Linux Secret Service
compatibility test checks credential lookup, renewal, account separation
and deletion in an isolated session.

## Rollout checklist

| Check | What to inspect |
| --- | --- |
| Published installer | OS and architecture, SHA-256, source commit, and build workflow from the [release manifest](downloads.md). |
| Recording and upload | Virtual-source report with source coverage, server-confirmed receipts, and a matching manifest. |
| Deployment | Helm install and migrations with a least-privilege runtime DB login, readiness, and a rehearsed upgrade and restore. |
| Physical workstations | Test the approved signed packages on Windows x64, Intel and Apple Silicon macOS, and Linux X11 and Wayland. Record sign-in, operator confirmation of permission prompts, device changes, sleep, disk pressure, upload recovery and manifest and receipt reconciliation. Exercise managed logout and reboot on Linux. |
| Production capacity | Sustain 5,000 concurrent recordings for two hours using one display, camera, and microphone per session, with 50 of those sessions viewed live. Retain control API latency and error rates, provider upload and checksum evidence, manifest and receipt reconciliation, reconnect results, and validation and analysis queue drain times. |
| Final deployer pilot | Record final installer hashes alongside the unsigned package provenance. Verify clean install, signed update acceptance and rejection, and a schema-compatible rollback using the exact artifacts intended for rollout. |
| Enabled models | Match model hashes and approved profiles to labelled quality and resource measurements on the target hardware. |

The five screenshots show one synthetic session from the Ubuntu 22.04 desktop
and Chromium in [installed-app run 47550544298](https://github.com/BelOAI/proctoring/actions/runs/47550544298).
The v0.1.4 desktop qualification build came from commit
`1768155e8456a0e9ecd57078964ca9781247355c`. The test used Hydra PKCE,
disposable PostgreSQL and S3Mock, and generated display, camera, and audio
fixtures. The reviewer played signed evidence and saved a note. The API
returned HTTP 403 for a different session and a different collection.

For additional qualification, use the [fMP4 report reconciler](https://github.com/BelOAI/proctoring/blob/main/scripts/fmp4_qualification_report.py), [bounded control-plane driver](https://github.com/BelOAI/proctoring/blob/main/scripts/synthetic_control_load.py), and [LiveKit qualifier](https://github.com/BelOAI/proctoring/tree/main/tools/live-view-qualifier) on explicitly configured test infrastructure. Retain the revision, chart and app versions, environment, and report with each result.
