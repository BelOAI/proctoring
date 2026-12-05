# Evidence and media formats

## Evidence states

| State | What it confirms |
| --- | --- |
| Storage confirmed | The storage provider returned a receipt for the object registered by the client. |
| Session submitted | The API accepted the manifest and recorded a submission receipt. |
| Media valid | Validation finished and the object is eligible for playback. |
| Coverage gap or unavailable | The source has no recorded media for that interval. |

For object sizes up to 8 MiB, use a single presigned PUT. The provider verifies the full-object SHA-256 when its checksum integration supports it. Multipart uploads verify part MD5 and provider ETags and check the final byte count. The multipart full-file SHA-256 remains a client declaration. Use the receipt fields to distinguish those verification paths.

## Fragmented MP4 profile

A valid `fmp4-v1` object is a self-initializing ISO BMFF file for one source and one track. Write an `ftyp` and `moov` with track defaults in `mvex/trex`, then one or more complete `moof`/`mdat` pairs. Sample sizes and offsets must resolve to that fragment's media data. Use AVC (H.264) video with an independent IDR first sample, or AAC-LC audio. The object limit is 64 MiB. Each registered source interval is at most 30 seconds.

Query `GET /v1/sessions/{session_id}/capabilities?media_profile=fmp4-v1` with the admitted session credential before registering objects with that profile. Roll out server support before deploying new writers. Use `video/mp4` or `audio/mp4` as the content type. An object registered without a profile follows the earlier MP4 compatibility path.

The validator derives presentation span from track timescale, decode time, sample duration, and composition offsets. Decode and presentation start at object time zero and decode time stays continuous. The encoded-media duration bound permits two AAC-LC access units for priming and padding. The API separately bounds the registered capture interval. Use source coverage and the registered session times for reviewer timelines.

## Resolve interrupted evidence

The client preserves ambiguous staging files across restarts. It can salvage a prefix ending at a complete fragment only when the prefix validates and the persisted metadata binds it to the session, source, object, and deadline. Coverage after that interval is unavailable. The current Linux and Windows AAC recovery markers lack the metadata needed for prefix salvage.
