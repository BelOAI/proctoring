# Linux capture backend

This isolated native crate is the Linux feasibility slice for the desktop
toolkit. It targets x86_64 Linux with glibc 2.35 or newer.

## Implemented in this slice

- Wayland/compositor monitor permission flow through XDG ScreenCast portal.
  The portal response includes selected streams and a PipeWire remote FD. The
  session stays alive for the lifetime of the returned handle. Source IDs keep
  PipeWire serials where available because node IDs can be reused.
- Portal-authorized raw monitor video ingest through PipeWire. `VideoCapture`
  connects one stream per selected monitor, copies at most 64 MiB per frame to a
  bounded queue, timestamps callback receipt in the shared monotonic clock, and
  reports topology, stream start/pause/recovery/failure, and per-source dropped
  frames. Dropped frames are surfaced on the next delivered frame.
- X11 monitor discovery through RandR 1.5 and per-monitor root-window capture.
  The adapter is selected when `XDG_SESSION_TYPE=x11` (or when only `DISPLAY`
  is available), captures each active monitor by stable RandR name, converts
  bounded TrueColor pixels to packed RGBA, and forwards frames through the same
  bounded event queue and session clock as Wayland. X11 access is controlled by
  the existing X server credentials; there is no portal consent dialog.
- X11-only input counts through the RECORD extension. A dedicated reader
  reduces core key presses, pointer motion, button presses, and wheel buttons
  to category counters. It discards the raw 32-byte event immediately and
  never reads keycodes or pointer coordinates. It refuses Wayland/XWayland and
  reports unavailable if the server does not expose RECORD.
- Camera permission flow through the XDG camera portal, returning a scoped
  PipeWire remote FD. Device inventory is discovered only on that scoped
  remote after consent, and recording re-resolves the chosen local node name
  against a fresh portal remote rather than reusing a PipeWire global ID.
- Camera ingest through a dedicated PipeWire stream and two-frame bounded
  queue. It uses the shared monotonic clock, records as `camera:primary`, and
  journals stream start, interruption, recovery, unavailable, and dropped
  frame events. Camera frames are excluded from display live-view and OCR taps.
- Native PipeWire audio device enumeration and input capture through CPAL.
  Callers select a microphone or a PipeWire monitor device explicitly and label
  it as `Microphone` or `SystemAudio`.
- A shared monotonic session clock and bounded audio callback queue. Callback
  pressure is visible through a dropped-callback counter; stream errors surface
  as discontinuity messages.
- A bounded `/proc/<pid>/comm` process snapshot for host-authorized process-risk
  checks. PIDs are transient iteration inputs only; executable paths, arguments,
  IDs, and unmatched names are not persisted. Unreadable entries, the 4,096
  process cap, and possible 15-byte `comm` truncation produce partial results.
  The Tauri recorder uses the admitted exact-basename policy from the OS
  credential store and emits `analysis.process_risk` matches or explicit
  unavailable events at the host-selected cadence.

The crate is wired into the Tauri application on Linux. The Rust desktop
runtime requests portal consent for Wayland displays, opens participant-selected
PipeWire audio devices, encodes separate 30-second MP4 segments with FFmpeg,
and persists segment metadata, coverage, and lifecycle events in the local
journal. FFmpeg must be supplied externally with `libx264` and AAC enabled.
Staged evidence is preserved and blocks a new recording when it cannot be
reconciled safely. The timestamp is when PipeWire delivers a callback, not a
hardware source timestamp.

The Tauri adapter also exposes a bounded display-frame tap for a Linux-only,
display-only LiveKit publisher. Publisher frames are dropped from a separate
two-frame queue when slow; they do not block or alter recording. Camera stream
selection and ingest are connected but have not been built or exercised on a
Linux host or qualified with physical cameras. The integrated Linux shell has
recovery for finalized MP4/marker pairs and journal-copy interruption, but incomplete or
ambiguous FFmpeg output is preserved and blocks restart. The Wayland capture,
encoder, and publisher paths have not been built or exercised on a Linux host
or packaged into a signed installer. They do not pass native feasibility or
recovery qualification gates yet. X11 multi-monitor capture and the new `/proc`
process-risk adapter are integrated but have not been built or exercised on a
Linux host.

## Linux build dependencies

On Debian/Ubuntu, install the native PipeWire development files, D-Bus and
ALSA headers, and pkg-config before building. X11 display and input capture use
the Rust `x11rb` protocol client; display capture requires RandR 1.5, and input
counting requires the X11 RECORD extension:

```sh
sudo apt-get install libpipewire-0.3-dev libdbus-1-dev libasound2-dev pkg-config
cargo check --manifest-path desktop/native/linux/Cargo.toml --locked
```

The desktop shell adds this path dependency only in its Linux target table and
connects `PortalDisplaySession::take_pipewire_remote` and
`PortalCameraSession::take_pipewire_remote` to native PipeWire stream readers
and the local segment writer. Camera inventory prompts for XDG camera portal
access; only nodes exposed by its scoped remote are listed. The portal must be
available in the runtime desktop session for Wayland. Wayland source selection
requires an XDG ScreenCast portal and PipeWire; permission denial or portal cancellation is
reported as a failure, never treated as an empty successful recording. On X11,
all active RandR monitors are selected for a recording and use the current X
server authorization; this path remains subject to Linux host qualification.

## Contract and upstream references

- The [XDG ScreenCast portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html)
  handles source selection and returns authorized PipeWire stream IDs.
- [PipeWire streams](https://docs.pipewire.org/group__pw__stream.html) carry
  media and timing metadata consumed by the desktop ingest worker.
- [CPAL](https://docs.rs/cpal/latest/cpal/) exposes native PipeWire audio
  streams and reports device removal and permission errors.
