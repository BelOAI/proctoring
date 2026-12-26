# Standalone proctoring verification

**Release decision — hold.** This report covers local changes on top of
`4ec50aa7a817b29ec6d5d2fe7cb61ea0855bec6e` on 26 December 2026. The tests
ran on an Apple Silicon development Mac with synthetic media. No participant
recordings or production databases were used. This local report does not certify a signed or promoted release.

## Evidence

| Test group | Passed | What was exercised |
| --- | ---: | --- |
| Rust workspace | 203 | Contracts, runtime, journal and upload recovery, server, analysis worker, PostgreSQL migration acceptance |
| Platform entitlement service | 10 | Separate PostgreSQL migration, host settings, invalid settings and issued claims |
| Native analysis fixtures | 2 | Ignored-by-default gaze adapter and ONNX speech-overlap tests run separately against synthetic inputs |
| Linked desktop library | 50 | macOS host, policy rechecks, portable callback socket, session recovery, shared and host-compatible adapters |
| Swift | 22 | Capture selection, synthetic audio, virtual fMP4, interruption, queue bounds and preview |
| Desktop browser | 38 | Chrome with mocked native commands, 32 device cases for each of three platforms, English and Russian workflows |
| TypeScript, Python and React SDKs | 46 | 13 TypeScript, 16 Python and 17 review component tests |
| Repository scripts | 53 | Packaging including synthetic PE and ZIP checks, load driver and qualification report validation |

Docker PostgreSQL verified 31 server and three eligibility migrations.
The recovery integration test exercised an offline daemon kill and restart,
transfer-only authorization, a private spool, quota enforcement and receipt
retrieval. Synthetic media and local HTTP storage verified scoped HLS,
annotation policy, revocation and a second worker attempt. In-memory OCR
on a rendered sample returned only the approved rule ID. Two unsigned arm64
debug DMGs from the same executable passed image and mounted profile checks.
Chromium, WebKit and an emulated iPhone exercised the review fixture.
A saturated host initially timed out during connection warmup and one upload
test. Startup now holds connections in batches of four and retries timed-out
acquisitions up to twice. Each runtime acquisition retains its two-second
timeout. The database script runs tests serially. Concurrent load remains an
independent release gate.

The OCR tests exercise oversized legacy payloads, repeated journal opening,
acknowledged and pending rows, a lost response after commit, a conflicting
retry, and filtering of stored and forwarded event bodies. See the
[operational procedure](../operate/operate-and-recover.md#upgrade-ocr-event-storage)
for previously deployed copies.

The final Swift fixture produced 42 fMP4 files over 30 seconds. FFmpeg decoded
all six files for each of four synthetic display sources, one camera, one
microphone and system audio. File sizes matched the fixture manifest.
The synthetic C and ONNX models establish interface behavior only.

## Reproduction

- Run `bash scripts/test-postgres.sh`. It owns a disposable Docker database.
- Run `bash scripts/check-contracts.sh` and `python3 -m unittest discover -s scripts`.
- Run `cargo test --locked --manifest-path desktop/src-tauri/Cargo.toml --lib`.
  The linked local build used the matching cached LiveKit WebRTC
  `mac-arm64-release-webrtc-a545de4` via `LK_CUSTOM_WEBRTC`.
- Set `PROCTORING_FMP4_AUDIO_INPUT` to the absolute path of
  `crates/contracts/tests/fixtures/fmp4-audio-source.wav` and
  `PROCTORING_VIRTUAL_MEDIA_DIR` to an empty temporary directory before running
  `swift test --package-path desktop/native/macos`. With missing variables two
  tests are skipped. Check every manifest entry with
  `ffmpeg -nostdin -v error -xerror -i FILE -f null -`.
- In `desktop`, run `npm run build` and `npm run test:ui` with
  `PROCTORING_TEST_CHROMIUM` set to the test browser executable.
- Run `npm test` in each of `sdks/typescript` and `sdks/react-review` and
  `uv run --locked python -m unittest discover -s tests` in `sdks/python`.
- The gaze adapter instructions are in
  `crates/analysis-runtime/native/mediapipe/README.md`. The speech-overlap
  procedure is in `scripts/README.md`. The local ONNX runtime was 1.32.0.

## Remaining gates

| Owner | Evidence still needed |
| --- | --- |
| Desktop | Real Windows and Linux builds and device tests, physical macOS capture, device hotplug, busy inputs that fail only during open, virtual devices, permissions, all display selection and partial audio recovery |
| Distribution | Clean restricted-account installation, portable OAuth with a real issuer and WebView2, restart and offline submission, managed Linux upload after logout and reboot with account isolation |
| Analysis | Four hours on four cores and 8 GB, two 1080p displays, camera and microphone, measured combined RSS at most 512 MiB and CPU p95 at most 10% in 60-second windows. Exercise sustained and repeated pressure, in-flight work, fresh detector output and gap reconciliation |
| Server and review | Qualify recovery with production models and languages. Verify live viewing, HLS, scoped grants, timeline events, annotations and host integration end to end |
| Operations | Rehearse current packaged SDKs, real storage and LiveKit, Helm upgrades, rollback, failover and restore. Requalify contest load and validation-worker scaling on the same candidate. Reconcile every receipt, event and media interval |
| Release | Freeze the candidate and collect platform-specific package hashes, provenance, model qualification and final deployer sign-off |
