# macOS native capture feasibility slice

This isolated SwiftPM package is an initial native acquisition proof for
macOS 13+. It uses ScreenCaptureKit for each selected display and one selected
display's system audio, and AVFoundation for one camera and one microphone.
Samples carry a CoreMedia host-clock timestamp in nanoseconds. Video capture is
configured up to 1920×1080. The default queue is bounded to 64 events and
128 MiB; overload drops samples and emits
`samplesDropped` coverage events. Capture callbacks run on a dedicated queue,
and AVFoundation session startup/shutdown run on a separate queue.

## Build

On macOS with Xcode command-line tools installed:

```sh
cd desktop/native/macos
swift build -c release
# Optional Intel cross-compile from Apple Silicon:
swift build -c release --triple x86_64-apple-macosx13.0
```

The application must include `NSCameraUsageDescription` and
`NSMicrophoneUsageDescription`. Screen recording permission is requested by
ScreenCaptureKit/CGPreflightScreenCaptureAccess; the user may need to restart
the app after granting it. The command above only compiles this SwiftPM target;
it does not build the Tauri app or a signed installer.

## Encoded segment sink

`SegmentRecorder` is a dedicated-worker consumer for the coordinator queue. It
uses AVAssetWriter/VideoToolbox to write H.264 video and AAC audio to independent
MP4 files, rotates on 30-second monotonic session windows, and rewrites media
timestamps relative to a shared session origin. Capture discontinuities and
queue overload are emitted as coverage gaps. It preserves failed `.pending.mp4`
files and finalizes successful files with file and directory fsync followed by
an atomic rename. Before starting each AVAssetWriter, it writes an atomic,
fsynced recovery sidecar binding the object, source, segment index, session
timeline origin, and first sample timestamp. On restart, a matching partial MP4
is preserved and journaled as unavailable coverage through the latest durable
accepted-sample checkpoint plus a `capture.interrupted` event that marks the
remaining interval unknown. Checkpoints are fsynced at most once per second and
again before normal finalization. Recording can resume only when those bindings
are unambiguous and the host monotonic clock still shares the prior origin and
has advanced beyond the durable event cursor. A valid marker with no MP4 records
a one millisecond unavailable point with `partialMediaPresent: false`, then
advances that source's segment index. A complete `.recovery.pending` checkpoint
is promoted only when its stable identity matches; an incomplete temp is
removed only when a valid stable sidecar proves an earlier checkpoint. Orphaned
or mismatched files remain preserved and block restart. Call `consume` and
`stop` from one engine worker; do not call them from capture callbacks or the UI
thread.

The SwiftPM fixture test feeds synthetic BGRA frames through the encoder,
checks 30-second rotation, then decodes the resulting video MP4 with
AVAssetReader. Run it with `swift test -c release`.

## Current boundary

The Swift package is linked through the Tauri build script and C ABI into the
macOS Rust engine. An opt-in, latest-frame-wins display tap is enabled only
after an authorized LiveKit publisher lease; its native queue is bounded to
two frames/64 MiB, and Rust forwards through a separate two-frame queue. The
publisher sends display video only, includes queue-drop counts, and is
serialized with capture shutdown. The engine persists finalized segments and
sidecars and reconciles them on restart.

This source path is not yet a qualified packaged client. Capture with real
screen-recording permission and physical camera/microphone devices,
four-display behavior, device changes, sleep/resume, permission denial, Intel
packaging, and signed Tauri distribution have not been qualified. System audio
encoding remains unqualified. The macOS engine does sample the selected camera
into a latest-frame, bounded queue and runs the shared gaze adapter on a
separate Rust worker. It appends periodic `analysis.gaze` observations during
recording, including explicit unavailable/failed states outside calibration.
Without an externally configured, digest-pinned helper and model it records
unavailable results and never emits gaze coordinates. The helper/model and
gaze accuracy are not approved or qualified. See
the [native gaze runtime contract](https://beloai.github.io/proctoring/reference/analysis-capabilities.html)
for the helper
protocol and configuration. LiveKit Rust compilation and publish/subscribe
behavior still need macOS CI and device qualification evidence.

Display OCR samples each canonical display at most once every ten seconds.
ScreenCaptureKit downsamples to at most 2.1 megapixels before copying pixels;
the safety cap is 16 MiB, while the pixel limit makes each BGRA sample at most
8.4 MB / 8.01 MiB. The
native frame queue keeps one pending sample for each of up to four displays,
then Rust keeps one pending sample per display behind a single OCR worker.
Queue replacement is reported as `analysis.ocr_overload`. The two four-frame
queues each retain at most 33.6 MB / 32.1 MiB of sampled pixels. Including one
active raw/PPM inference sample and the peak temporary native-to-Rust transfer,
OCR pixel payload is conservatively bounded to about 91 MB / 87 MiB. This
excludes queue metadata and the capture framework's source buffers. OCR output
retains monotonic recording offsets and native/model provenance. Frames stay
in native code and do not cross Tauri IPC. Invalid bounded frame data produces
a `failed` result; if the native queue cannot identify its source, the client
records `display:unknown`. The Tesseract shared library and traineddata are not included in this
package; missing runtime/model data produces explicit `unavailable` results.
Journal serialization, locking, and append failures are kept in a bounded
error list and logged at shutdown without participant or media data. This path
has not been built or qualified on macOS hardware, and it does not establish
screen-text accuracy or full-screen coverage.

Native framework references: [ScreenCaptureKit capture](https://developer.apple.com/documentation/screencapturekit/capturing-screen-content-in-macos),
[AVCaptureSession](https://developer.apple.com/documentation/avfoundation/avcapturesession).

## Input activity privacy

Input activity uses a separate listen-only Core Graphics event tap on its own
utility thread. Before installing the tap it calls only
`CGPreflightListenEventAccess`; it never opens a permission prompt, requests
Accessibility access, or falls back to another input hook. If Input Monitoring
permission is absent or the tap cannot be installed, the journal receives
explicit `unavailable` count windows. Available windows contain only counts
of key-down, pointer movement/drag, pointer click, and scroll events. The tap
does not inspect key values, pointer coordinates, application names, or window
titles, and passes each original event through unchanged. Input Monitoring can
be granted in macOS System Settings; availability is determined at session
start and is not silently escalated.


Process-risk sampling uses the public AppKit `NSWorkspace.runningApplications`
API and retains only each application's executable basename. The API lists
Launch Services applications and omits background/non-GUI processes, so every
successful observation is marked `partial`; this is not a complete process
inventory. Enumeration is capped at 512 applications.
