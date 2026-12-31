# Evidence and media formats

## Evidence states

| State | What it confirms |
| --- | --- |
| Storage confirmed | The storage provider returned a receipt for the object registered by the client. |
| Pending review coverage | Evidence is registered but still uploading or awaiting media validation. It is not playable yet. |
| Session submitted | The API accepted the manifest and recorded a submission receipt. |
| Media valid | Validation finished and the object is eligible for playback. |
| Coverage gap or unavailable | The source has no recorded media for that interval. |

Reviewers with `review:read` may inspect coverage while capture and uploads are
active. The API returns short-lived playback URLs only for provider-verified,
media-valid objects; other registered intervals remain pending or unavailable.
Explicit gaps and unavailable intervals come from durable capture events. An
interval the API has not received is not inferred to be missing. Refresh
playback and coverage while the session is active so the timeline and signed
URLs stay current.

For object sizes up to 8 MiB, use a single presigned PUT. The provider verifies the full-object SHA-256 when its checksum integration supports it. Multipart uploads verify part MD5 and provider ETags and check the final byte count. The multipart full-file SHA-256 remains a client declaration. Use the receipt fields to distinguish those verification paths.

## Fragmented MP4 profile

A valid `fmp4-v1` object is a self-initializing ISO BMFF file for one source and one track. Write an `ftyp` and `moov` with track defaults in `mvex/trex`, then one or more complete `moof`/`mdat` pairs. Sample sizes and offsets must resolve to that fragment's media data. Use AVC (H.264) video with an independent IDR first sample, or AAC-LC audio. The object limit is 64 MiB. Each registered source interval is at most 30 seconds.

Query `GET /v1/sessions/{session_id}/capabilities?media_profile=fmp4-v1` with the admitted session credential before registering objects with that profile. Roll out server support before deploying new writers. Use `video/mp4` or `audio/mp4` as the content type. An object registered without a profile follows the earlier MP4 compatibility path.

The validator derives presentation span from track timescale, decode time, sample duration, and composition offsets. Decode and presentation start at object time zero and decode time stays continuous. The encoded-media duration bound permits two AAC-LC access units for priming and padding. The API separately bounds the registered capture interval. Use source coverage and the registered session times for reviewer timelines.

## Resume uploads and API relay

Direct uploads remain the default. For multipart objects, the client queries
the active provider upload and reuses matching, checksum-verified parts. If
the provider reports `NoSuchUpload`, the API replaces that upload ID under the
session's original upload deadline. Parts confirmed for other evidence objects
remain confirmed; only the affected object must be sent again if its provider
upload and parts have expired.

The optional API relay is disabled unless the operator enables it and sets
global concurrency, ingress, and egress byte-rate limits. A recorder must
select `ApiRelay` explicitly and provide its relay base URL. There is no
fallback from direct storage. Each relay request is bounded to 8 MiB and
checked against its registered size and checksum before being sent to storage.
See [Helm relay settings](../operate/deploy-with-helm.md#optional-api-upload-relay).

## Resolve interrupted evidence

The client preserves ambiguous staging files across restarts. It can salvage a prefix ending at a complete fragment only when the prefix validates and the persisted metadata binds it to the session, source, object, and deadline. Coverage after that interval is unavailable.

On Linux and Windows, the recorder saves an AAC checkpoint when it observes complete audio fragments. Recovery checks the saved checksum, recording metadata and accepted audio duration before using those bytes. If the checkpoint is missing, incomplete or invalid, the client preserves the original file and leaves the interrupted audio unavailable.
