# Linux capture dependency patches

These directories are minimally patched crates.io releases used by the Linux
capture backend:

- `cpal` 0.18.2 no longer enables PipeWire 0.3.53 APIs unconditionally. Its
  output callback falls back to the mapped buffer capacity when PipeWire has no
  requested-frame hint.
- `pipewire` 0.10.1 detects `pw_buffer.requested` from the installed headers.
  Older headers return no hint and use the existing `pw_stream_get_time` API.
- `libspa` 0.10.1 detects the optional raw video flags field and implements
  older SPA metadata inline helpers with their documented semantics.

The patches keep the same Rust PipeWire audio/video backends on Ubuntu 22.04's
PipeWire 0.3.48 headers and newer distributions. When updating these crates,
reapply the narrow compatibility changes and verify the Ubuntu 22.04 and
24.04 native capture and desktop jobs.
