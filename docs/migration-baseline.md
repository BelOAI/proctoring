# Migration baseline

This baseline separates implemented slices from qualification claims. A code
path marked `implemented` is still not production-qualified without packaged
client or server evidence. Compare it with the current worker/client inventory
before claiming parity.

| Slice | Implemented now | Not implemented / not qualified |
| --- | --- | --- |
| Admission and identity | Configurable versioned OIDC entitlement path, configured RSA allowlist, subject-bound server session credential, signed optional host reference in the durable admission event, Tauri system-browser PKCE admission and OS keyring credentials | BeloAI must prepare claims from current Platform eligibility and season retention and attach `ext.proctoring` to access tokens; external shared-secret setup, full issuer/audience/claim security qualification, and packaged callback/keyring qualification remain |
| Session events | Sequenced append with exact-content retries, PostgreSQL event table and durable outbox cursor | BeloAI must implement a per-collection cursor/projection consumer and connect it to participant/jury pages; external `projection:read` token setup and DB transaction/load/failover qualification remain |
| Evidence transfer | Presigned single PUT, 8 MiB resumable multipart API, durable local segment queue, idempotent event replay/ACK, typed integrity receipts (provider-verified whole-object SHA-256 for single PUT; provider-verified size plus part-MD5/ETag and client-declared whole-object SHA-256 for multipart), exact-object final manifest, Tauri background upload polling and explicit manifest/receipt/cleanup action; bounded ffprobe worker reports per-object validity | R2 multipart provider behavior; full decode/playback qualification; production object-store qualification; approved ffprobe binary packaging |
| Desktop | Tauri/React shell uses SQLite WAL core journal; atomic local segment store and bounded upload coordinator; PKCE admission and secure credentials; interrupted OAuth admission resumes from a short-lived keyring token; Windows bounded H.264/AAC segment writer with explicit coverage, staged recovery, and depth-one camera worker for face and gaze observations; the coefficient-only gaze calibration API and OS credential-store support exist, while Windows, macOS, and Linux clients expose backend availability and disable calibration until a native gaze backend is available; Linux Wayland/PipeWire portal-to-FFmpeg and X11 RandR display paths, portal-authorized camera capture, bounded audio, sampled OCR, and recovery; macOS capture segments feed the journal and a listen-only count-based input monitor emits explicit unavailable windows; Linux, macOS, and Windows have lease-gated display publishers plus bounded opt-in camera, microphone, and system-audio tracks sourced from active recording inputs; recovery regression tests run in platform-specific desktop CI jobs | Packaged device/recovery qualification; Linux FFmpeg packaging, camera device qualification, and full crash-recovery qualification; X11/Wayland multi-monitor qualification; production camera/display/audio parity; approved OCR runtime/model packaging and quality; approved face/gaze helpers and models; gaze accuracy and platform calibration monitor mapping/package qualification; speech runtime parity; approved transcription runtime/model and deployed output quality |
| Review | Reusable segment-aware synchronized player, bounded reviewer playback URLs, transcripts/findings API and timeline; persisted human annotations with exact-session/collection authorization and idempotent retries | Packaged media playability, automated findings generation, full review lifecycle |
| Live view | Viewer/publisher lease API, scoped LiveKit JWTs, host-issued source policy, session-bound participant consent/revocation and audit, 50-viewer guardrail and lease reaper; Linux Wayland, macOS ScreenCaptureKit, and Windows Graphics Capture display paths with bounded opt-in camera, microphone, and system-audio tracks from active recording inputs | Windows native capture checks pass; macOS Swift and Tauri host checks pass; Linux and cross-platform desktop CI provide target compilation. Packaged audio/video, physical devices, deployed reconnect/removal behavior, and 50-view qualification remain unqualified |
| Operations | OCI image/chart, migrations, database-claimed retention purge/status API, outbox-backed audit with scoped API, low-cardinality Prometheus metrics, immutable release scaffolding, synthetic control-plane load harness | Metrics scraping/auth and alert qualification, provider-version deletion qualification, production backup/restore and rolling-upgrade evidence, real 1,500/2,000-session plus 50-live-view qualification |

The current replacement is a toolkit foundation and must not be used to collect
production exam evidence yet.

## Observed legacy integration

The source checkout is maintained separately in the BeloAI repository. Its
checked-in baseline at migration start had materially different boundaries
from the replacement. The integration requirements below are a target contract;
no BeloAI source changes are part of this repository or assumed to exist.

- The desktop client is Electron and uses Hydra authorization-code + PKCE,
  refresh tokens, and a registered `beloai-proctoring://callback` URI.
- Hydra consent currently emits Kratos identity claims; it does not yet issue a
  proctoring entitlement. Platform's authenticated bootstrap remains the
  authority for participant eligibility, active registration/consent,
  proctoring windows, recovery and legacy session creation.
- The legacy service uses `/proctoring/v2`, PostgreSQL session state, direct
  signed object-store uploads, worker-managed multipart transfer, and a
  Platform projection path. Live review uses LiveKit/TURN separately from the
  recording archive.
- The production runbook records the `r2-md5-v1` protocol, with single PUT for
  new objects up to 8 MiB and 8 MiB multipart parts above that threshold.
  Replacement single-PUT support is not parity for that recovery path.

### Legacy behavior inventory

The following is a source inventory, not a claim that each path has passed the
current production qualification gates:

| Legacy capability | Source evidence to preserve or replace |
| --- | --- |
| Participant desktop | Electron OAuth/PKCE, device selection and permission probes, storage reservation, FFmpeg and native capture helpers, startup/recovery journals, explicit capture coverage and local evidence cleanup rules |
| Native media | Windows display/WASAPI/input inventory, macOS ScreenCaptureKit/AVFoundation, Linux PipeWire/Wayland and X11 paths, shared-clock events, stream restart and bounded native queues |
| Transfer | Segment/object registration, direct signed upload, 8 MiB multipart parts, durable upload-state recovery, checksum verification, resumable retries and terminal receipts |
| Live review | On-demand native publisher control, LiveKit credentials, viewer/session authorization, audio/video monitoring and reconnect/error handling |
| Analysis | Screen OCR in English/Russian/Belarusian, YuNet face presence, calibrated MediaPipe gaze, native speech-overlap inference, Whisper transcription, technical events and explicit detector availability/provenance |
| Jury workspace | Synchronized playback, transcript lookup, technical-alert filtering, notes, exception workflow, worker/jury projections and adjudication pages |
| Delivery and tests | Electron installer/signing/updater paths; native helper tests, packaged client checks, upload-recovery tests, server failure tests and load/E2E fixtures |

Evidence for these behaviors is primarily in `apps/proctoring-client/src`,
`apps/proctoring-client/native`, `apps/proctoring-worker/src/session_api`,
`apps/web/src/components/cabinet`, `apps/e2e`, and `packages/proctoring-models`.
The checked-in model registry pins runtime artifacts and hashes for gaze,
speech overlap, face detection, Whisper/VAD, and OCR language data; its source
checkpoint and model licenses are not interchangeable with first-party code.
No model bytes or participant fixtures were copied into this replacement.

The legacy checkout has no repository-root `LICENSE` file. Review source-code
redistribution rights before copying implementation into this Apache-2.0
toolkit; retain per-model and native dependency terms independently.

BeloAI-side authorization, consent claims, participant/jury integration, and
projection delivery are external migration tasks. This repository contains
the toolkit contract and standalone change feed only; it does not modify or
depend on BeloAI source code. Those host changes must be implemented and
qualified in the BeloAI project before integration or cutover.

| Capability | Replacement acceptance | Status |
| --- | --- | --- |
| Capture and local durability | Four displays, camera, mic, system audio; restart and device-change recovery | macOS AVAssetWriter fMP4 objects are bounded and validated before journal import; interrupted writer output salvages only a bounded validated prefix and preserves the original; Windows salvages complete validated video fragment prefixes while interrupted AAC remains preserved with unavailable coverage; Linux libav fMP4 finalization and video-prefix recovery use persisted timing checkpoints while interrupted AAC remains unavailable; Linux Wayland/X11 capture and portal-scoped camera paths remain implemented; none of these slices establish packaged capture/recovery or physical-device qualification |
| Evidence transfer | Segment upload during recording, checksums, resume, explicit gaps | Local store/uploader and server multipart slices implemented; macOS and Linux segments queue locally; bounded container validation implemented; provider qualification and full parity remain unqualified |
| Playback and review | Synchronized sources, timeline, transcripts, notes and findings | Segment URL and player slices implemented; bounded post-session transcription worker and transcript persistence are implemented, but approved runtime/model quality, full decode/playability, packaged integration and full review remain unqualified |
| Live review | On-demand viewing, 50 simultaneous sessions, optional microphone with per-session consent | Lease/token API, source policy/consent, and display plus bounded microphone publisher paths implemented for Linux, macOS, and Windows; packaged media, deployed reconnect/removal behavior, live camera/system-audio, and 50-view qualification remain unqualified |
| Authorization | Host JWT claims, subject-bound admitted credentials, explicit session revocation | Admission/revocation slices implemented; full security and outage qualification unqualified |
| Analysis and transcription | OCR, face presence, gaze, speech overlap, transcripts, and process risk with detector provenance and unavailable states | Linux, macOS, and Windows display OCR emit local events with timeline offsets and explicit runtime status; macOS ScreenCaptureKit and Windows sample each canonical display at most once per 10 seconds, downsample before copying, and keep fair bounded per-display queues; model-free audio-level events are implemented; bounded Windows camera sampling writes face-presence and gaze events on a separate depth-one worker, with exact frame timestamps and explicit unavailable/uncalibrated states; Windows, macOS, and Linux participant flows collect nine ordered targets during active recording, accept three confident estimates per target, persist only session/display-bound fitted coefficients in the OS credential store, and restore them only for that session/display; raw frames/features never cross Tauri IPC or persist; the external gaze helper/model remains unapproved and gaze accuracy/package/monitor mapping remain unqualified; post-session worker decodes coverage-approved bounded audio windows and persists speech-overlap findings through a durable retry queue, but requires an externally approved pinned helper/model; privacy-preserving input aggregation is connected to Windows, Linux X11, and macOS recording, with explicit unavailable intervals on hook/permission failures and unsupported Wayland/X11; signed host entitlements can carry a bounded exact-basename process policy, which the server validates and binds to admission, returns to the admitted client, and Windows/Linux/macOS clients cache in the OS credential store for outage tolerance; Windows Toolhelp snapshots and Linux `/proc/<pid>/comm` snapshots run at the host cadence and persist only matching basenames/rule IDs or explicit unavailable/partial states. Linux results may be partial because `/proc` entries can be inaccessible and `comm` values can truncate at 15 bytes. macOS uses a bounded public AppKit GUI-application snapshot and marks every successful process observation partial because background/non-GUI apps are omitted. No host process rules are defined here; native target builds pass CI, but packaged qualification remains incomplete. Approved model packaging/accuracy and deployed transcription quality remain unqualified or unimplemented |
| Scale | 1,500 sessions / 2 h plus 2,000-session headroom run | Not run |

Use generated synthetic evidence for load tests. Do not copy production
recordings, tokens, diagnostics, or user metadata into this public repository.
Historical evidence remains in the private archive and is not imported by the
new service.
