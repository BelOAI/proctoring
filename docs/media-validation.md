# Stored media validation

The server validates media only after a session manifest is complete and the
object has a verified storage receipt. A PostgreSQL lease queue lets multiple
server replicas claim work without duplicate validation. The worker downloads
one bounded object per worker at a time to a private `0600` scratch file,
enforces the registered size (maximum 5 GiB), and removes the scratch file when
the probe finishes. `MEDIA_VALIDATION_WORKERS` defaults to 1 and is bounded to
4; object storage access also shares the server's storage semaphore.

Configure `mediaValidation.workers`, `mediaValidation.ffprobePath`, and
`mediaValidation.tmpdir` in the Helm values. Set the executable path to the
approved ffprobe binary. The worker probes each
MP4 with allocation, probe-size, stream-count, output-size, and 15-second
process limits. It checks that ffprobe can parse the container and find the
audio or video stream declared by the registered content type. If ffprobe is
missing, the process times out, storage is unavailable after bounded retries,
or scratch space cannot be used, the object reports `unavailable`; it is never
marked valid without a successful probe. Malformed containers, mismatched size,
unsupported types, and missing expected streams report `invalid`.

Per-object status is `pending`, `valid`, `invalid`, or `unavailable`. A completed
session reports `complete` only when every verified object is `valid`; any
invalid or unavailable object makes the session-level status `failed`. The
worker writes `evidence.media_validated` and
`session.media_validation_updated` events to the durable outbox.

This is a bounded container/stream probe, not full decode or playback
qualification. It does not establish capture coverage, synchronization, codec
quality, transcription correctness, or that every frame can be decoded. Keep
media validation separate from capture, storage, and review conclusions.

The scratch directory defaults to `/tmp/proctoring-media-validation` and can be
changed with `MEDIA_VALIDATION_TMPDIR`. Provision enough private ephemeral disk
for the configured number of simultaneous maximum-sized objects before enabling
the worker. Do not enable this against untrusted ffprobe builds.
