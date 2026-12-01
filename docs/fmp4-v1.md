# Recording media profile fmp4-v1

An evidence object is a single-source, self-initializing fragmented ISO BMFF
file. It starts with `ftyp` and `moov`, including one track and
`mvex/trex` defaults for that track. At least one complete `moof` followed
by `mdat` is required. Fragment sample offsets and sizes must resolve inside
that fragment's media data. Video is AVC (H.264) with configuration in the
init and an independent IDR as the first sample. Audio is AAC-LC. Each object
has its own init and can be decoded on its own. The maximum object size is
64 MiB.

Record separate objects for displays, camera, microphone and system audio.
Keep the existing per-source segment index and object ID. Each registered
object covers at most 30 seconds; normally finalize a new object every 30
seconds while a source is active. Container presentation
time is object-local and registration describes the actual session interval.
Report missing coverage explicitly. Publish only validated, durably closed
objects. Open or ambiguous staging files are retained across restart.

Interrupted-output recovery is conservative. A client may create a new object
only from a parser-identified prefix ending at a complete `moof`/`mdat` pair,
after validating that prefix as a closed object and binding it to persisted
session, source, object, and deadline metadata. The original interrupted bytes
remain preserved; coverage after the recovered interval is explicitly
unavailable. Recovery is disabled when the available marker cannot map media
time to capture time within the 30-second registration limit. In particular,
the current Linux and Windows markers do not support AAC prefix salvage because
priming, padding, and resampler delay are not represented. This policy does not
claim cross-encoder audio synchronization qualification.

The API profile name is `fmp4-v1`. Send
`GET /sessions/{session_id}/capabilities?media_profile=fmp4-v1` to request
acknowledgement of support. Roll out server schema and profile support before
distributing fMP4 writers. Registration stores the optional profile with the
immutable object metadata and playback returns it when present. A missing
profile identifies earlier toolkit evidence and retains its existing
compatibility path. The media
types remain `video/mp4` and `audio/mp4`. Storage confirmation and media
validation remain distinct.

For fMP4, server validation derives the track presentation span as rational
media ticks using the track `mdhd` timescale, fragment `tfdt`, sample durations
from `trun`, and composition offsets. Decode timestamps must start at object
time zero and remain continuous across fragments; presentation time must also
start at zero. The 30-second encoded-media bound allows up to two AAC-LC access
units (1,024 samples each at the declared sample rate): one for encoder
priming and one for a padded final frame. Video gets no padding allowance. The
registered capture interval is separately limited to 30 seconds. The validator
does not claim an exact match between
container duration and `started_at_ms`/`ended_at_ms`; that requires
cross-encoder qualification of AAC delay and trimming.

Synthetic parser fixtures in `crates/contracts/tests/fixtures` were made
from FFmpeg's `testsrc2` (64×48, 10 fps, 1 second, x264 GOP 5 with B frames
disabled) and `sine` (440 Hz, 48 kHz, 1 second, AAC-LC). The directory also
contains a two-second mono PCM WAV tone used as macOS AVAssetWriter input.
Both MP4 muxers used
`empty_moov+default_base_moof+frag_keyframe`. These are format fixtures
and carry no participant data.
