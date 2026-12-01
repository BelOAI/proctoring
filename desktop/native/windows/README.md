# Windows native capture backend

This crate is the Windows acquisition slice for the Tauri engine. It uses
Windows Graphics Capture for selected displays, WASAPI for default render
loopback and microphone capture, and optionally WinRT `MediaCapture` for an
explicitly selected camera. Camera IDs are stable Windows PnP identifiers;
selection never silently falls back to another device. Frames are copied to
bounded BGRA8 buffers and use the same monotonic origin as display/audio
packets. Worker threads emit raw timestamped packets through one bounded queue
with a shared monotonic origin. Queue overflow becomes explicit coverage
metadata in the Tauri recording adapter.

## Integration

The Tauri Windows adapter now starts `CaptureRuntime::start_with_camera` on a
dedicated recording worker, encodes each selected display and camera to
source-specific H.264 MP4, and writes microphone/system-audio sources to
AAC-only MP4 segments. Finalized segments go through the Windows segment sink
into the SQLite-backed local evidence journal. Stop shuts down acquisition,
drains the bounded packet queue, finalizes encoders, appends a terminal event,
and leaves session upload/finalization to the shared client engine.
The video track is capped at 30 fps; faster Graphics Capture updates inside an
already covered frame interval are skipped so encoded sample durations do not
overlap. Audio packets that overlap the preceding packet are reported as
unavailable instead of being written into a structurally invalid track.

Display frames are also sampled for native OCR at most once per canonical
display source every ten seconds. The recording worker makes a bounded
nearest-neighbor sample (maximum 2.1 megapixels and 16 MiB) and queues one
pending sample per display. One OCR worker processes samples serially, so a
four-display burst retains all four samples while keeping total outstanding
samples at four pending plus one active. Each raw sample is at most 8.4 MB at
four bytes per pixel, bounding sample pixel storage to 42 MB / 40.1 MiB total;
the active PPM conversion adds at most 6.3 MB. Tesseract C API initialization/inference and journal writes run on the separate
OCR worker. The adapter normalizes Windows Graphics Capture's
`Rgba8`/`Bgra8` format names before conversion and preserves source pixels'
channel order. OCR never sends frame pixels through Tauri IPC. Results use the
shared `analysis.ocr` event with recording timeline offsets, runtime/model
provenance, and explicit unavailable/failed states. Queue saturation is
recorded separately as `analysis.ocr_overload`. The Tesseract shared library and its traineddata
are not bundled, so absent runtime/model files produce unavailable results.
This integration has not been built or qualified on Windows hardware; it does
not establish OCR accuracy or full screen-text coverage.

The native capture queue has 4 slots and rejects new media when saturated.
Frames are capped at 32 MiB and audio packets at 4 MiB before enqueue. The
vendored MIT `windows-capture` encoder fork has bounded input queues of 2 video
frames and 8 audio packets per encoder; blocking back-pressure occurs only on
the recording worker, and native queue overflow becomes an explicit coverage
gap. This
preserves latency and makes queue loss observable; it is not a substitute for
the downstream durable segment queue. Audio packets use the Windows shared
audio-engine mix format. System audio is captured from the default render
endpoint; microphone uses the default capture endpoint. The microphone binds
to its startup endpoint and reports stream errors as `SourceUnavailable`.
System loopback requests Windows' default-render client with automatic
routing. Behavior across render endpoint/mix-format changes still needs
Windows-device qualification. The recording adapter accepts signed-session
deadlines, requires an explicitly selected camera and microphone, and stops at
the recording deadline. Before capture starts it reconciles sidecar-bound
finalized segments against the SQLite journal. A crash after the finalized
sidecar but before the MP4 rename can complete that rename and import the
segment. A matching journal row can repair missing coverage/event writes.
Pending encoder work is recorded as a partial coverage gap; malformed
sidecars, mismatched checksums, and unmatched media are recorded as
unavailable/corrupt/orphan coverage. Recovery receipts make those
classifications stable across restarts. Recovery never deletes staged evidence.
The 60-second probe remains separately available and discards raw packets; it
is not the recording path.

The Media Foundation encoders write staging MP4s under the OS application data
directory. An atomic JSON sidecar binds each staged segment to its session,
source, object ID, index, time window, deadline, content type, size, and
SHA-256. The journal sink accepts only finalized files with an MP4 `ftyp` box
and persists checksums and captured coverage. Media and sidecars remain in the
evidence directory after journal acceptance so startup recovery can reconcile
the cross-file/journal boundary. After a confirmed manifest, only staged pairs
whose IDs are in that immutable manifest and whose sidecar/hash still match are
removed; ambiguous recovery receipts and artifacts remain. This is structural
validation only; server-side bounded `ffprobe`
checks run after manifest completion. Neither proves full decoding/playability.

The shared Tauri command registry exposes
`windows_recording_start`, `windows_recording_status`, and
`windows_recording_stop`. The adapter has not been built as a Windows Tauri
client or exercised on Windows 10/11 hardware; permission prompts, device
delivery, sleep/resume, restart behavior, and real frame/audio rates remain
unqualified.

## Input activity and process risk

The crate also exposes `WindowsInputSampler` and
`evaluate_process_snapshot` for the shared `proctoring-analysis-runtime`
activity core. Input sampling installs low-level keyboard and mouse hooks on a
dedicated message-pumping thread. It counts key-down events, pointer movement,
button presses, and wheel events in five-second windows. Key codes, typed text,
pointer coordinates, wheel magnitude, and injected input are discarded in the
hook callback. Poll at least once per second; call `stop` with a monotonic
session timestamp and persist its unavailable observation when ending a
sample. Hook installation failure is returned as an error and must be stored
as unavailable coverage by the caller. Windows does not show a separate
per-app permission prompt for these hooks; access can still fail under desktop,
integrity-level, or policy restrictions.

Process enumeration uses Toolhelp and returns at most 4096 executable
basenames. It never reads process paths, IDs, arguments, or window titles.
Enumeration errors are explicit; cap overflow preserves known matches and
produces a partial process-risk observation. The caller passes the host-issued
`ProcessRiskPolicy` to `evaluate_process_snapshot`; this crate defines no
application or prohibited-process list, and unmatched executable names are
filtered by the shared evaluator. Process snapshots should be captured at the
host's configured cadence and kept within the admitted session window.

The count-only input sampler is connected to the Tauri recording lifecycle;
its fixed windows and unavailable intervals are appended to the local session
journal. Process enumeration remains a standalone adapter until the host
supplies a trusted process policy through the participant workflow. Windows
hook delivery, policy restrictions, and sampler timing still require packaged
Windows 10/11 qualification.

## Build and qualification

Build this crate on Windows 10/11 x64 with Rust 1.85 or newer:

```powershell
cargo check --manifest-path desktop/native/windows/Cargo.toml --locked
```

This source slice has not been run on a Windows host. Cross-compilation can
check Rust types but cannot qualify capture permissions, monitor enumeration,
WASAPI devices, sleep/resume, system-audio coverage, package signing, or Tauri
installers. The approved platform gate still requires a packaged client on
supported Windows 10 and Windows 11 machines, including four monitors,
permission denial, display/audio device changes, restart recovery, and overload
reconciliation.

Platform APIs: [Microsoft Windows Graphics Capture](https://learn.microsoft.com/en-us/windows/apps/develop/media-authoring-processing/screen-capture)
and [WASAPI capture](https://learn.microsoft.com/en-us/windows/win32/coreaudio/capturing-a-stream).

Third-party native dependencies retain their upstream terms:
[`windows-capture`](https://crates.io/crates/windows-capture) (MIT) and
[`wasapi`](https://crates.io/crates/wasapi) (MIT/Apache-2.0).
