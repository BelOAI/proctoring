# Release verification

The [v0.1.7 prerelease](https://github.com/BelOAI/proctoring/releases/tag/v0.1.7) records `virtualized-ci-only` qualification. Hosted CI checks packages on Windows, Linux and macOS. The installed application recording scenario uses virtual sources on Ubuntu. Evaluate each physical capture device and the permissions on its intended operating system before a rollout.

The ordinary CI run checks the two provisioned profiles inside the final packages. It exercises the Windows installer and portable ZIP, mounts each macOS DMG, extracts DEB and RPM payloads and launches the portable Linux archive containing the matching AppImage. Each client must accept its own configuration digest and reject the other. The startup probe exits before sign-in and device capture.

The candidate CI workflow also runs native Windows Media Foundation encoding tests and macOS Swift capture tests with synthetic media. The macOS job requires actual video, audio and interrupted display output. These checks do not exercise physical devices or OS permission prompts.

The upgrade job builds the v0.1.7 server and worker from commit `08f371d`. It interrupts an upload, upgrades the API, retries analysis with the prior worker and reopens the restored database with the prior runtime. Check the job result for the exact candidate commit before relying on that rollback path.

The fMP4 report checks that captured ranges match the union of recorded objects and that gaps are explicit. Include the original manifest request's `final_event_sequence` to compare the canonical digest with the receipt. Older exports without that field only compare the two reported hashes. The Linux API integration checks the digest independently from the request on every ordinary run.

## Read the candidate evidence

Use the push and extended CI runs for the same commit on `main`. Check the job results before relying on the corresponding reports. An earlier run, a skipped job or a failed fixture cannot qualify a later package.

| Check | Evidence and limits |
| --- | --- |
| Progressive upload | The `progressive-upload` artifact contains ten 30-second FFmpeg windows per synthetic source, the request, storage receipts and reconciled manifest. The job compares measured serial transfer throughput to the aggregate media bitrate. This measures a disposable container network. The separate short fMP4 fixture deliberately omits these timing conditions. |
| Offline transfer | A disposable VM queues a finalized file with no network adapter. On a second kernel boot the packaged systemd service must recover the file, return the same verified receipt on retry and clear its stored credential and media. The host submits the manifest and checks PostgreSQL and S3Mock independently. The VM does not exercise a graphical session or a participant login. |
| Installation and update | Windows tests use a standard account to exercise NSIS and a relocated portable ZIP. The updater job uses disposable keys and the Tauri verifier. Test the final installer, signed feed, OS trust prompts and rollback on the deployment machines. |
| Native analysis | Separate jobs supply a C gaze adapter, a synthetic ONNX graph and a Tesseract frame. Each Rust test must execute exactly once. Production models still require their own quality and resource checks. |
| Extended capture | The Linux, Windows and macOS clients use generated media. The installed Linux scenario also interrupts a storage upload and checks review after reopening. A physical source or permission prompt still requires a workstation. |

The physical-device, production-capacity, and final-deployer-pilot checks below
are required before production rollout; they are not completed results in the
published manifest. A successful Helm install, `/readyz` response, or virtual
source run does not satisfy these checks.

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

## Rust dependency advisory scan

CI runs RustSec `cargo-audit` on the workspace, entitlement service, Tauri
desktop, Linux and Windows capture crates and live viewer qualifier.
Review the results for the exact candidate before release. Both
services now use `time` for PostgreSQL timestamps and UTC deadlines. The
wire format still uses Unix seconds for deadlines and milliseconds for
consent receipts.

The desktop and live viewer LiveKit dependencies still require `chrono`, which RustSec flags as
[unmaintained](https://rustsec.org/advisories/RUSTSEC-2026-0543.html).
Review the GTK 3 and D-Bus dependency warnings when updating Tauri. The
Linux Secret Service compatibility test uses an isolated session to check
legacy credential lookup, renewal, account separation and deletion.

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
