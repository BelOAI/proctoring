# Review a submitted recording

The review API separates evidence receipt, media validation, machine analysis,
and human decisions. A storage receipt proves the expected objects were
stored; playback is available only after the recording is submitted and media
validation marks an object valid. Automated findings and transcripts are not
human adjudications. Human notes are stored separately as annotations.

## Grant reviewer access

Issue a reviewer access token scoped to the exact session or its collection,
with `review:read`; add `review:annotate` only for reviewers allowed to write
notes. The reviewer entitlement and scope are described in [custom platform
integration](platform-integration.md#configure-the-issuer-and-map-your-assessment).
Keep reviewer bearer tokens on the trusted host backend. Do not expose them to
the browser or pass them to a participant client.

## Confirm submission and validation

Use the host's change feed or session status to confirm that the participant
submitted a completed manifest and that storage completed. Then request
`GET /v1/sessions/{session_id}/playback` with the reviewer token. The response
can include pending, invalid, or unavailable media entries without playback
URLs. Use only items with a non-null URL and valid media-validation status.
Playback URLs are short-lived (up to five minutes), scoped to the object, and
cannot outlive the token or retention deadline. Reload the playback page when a
URL expires. See the [API contract](openapi.yaml) and
[deployment verification journey](deploying.md#verify-a-recording).

## Add playback and notes to a host application

The [React review package](../sdks/react-review/README.md) provides a timeline
workspace, synchronized playback, coverage display, and annotation controls.
Load the authorized playback objects, coverage, and annotations through the
host backend. The SDK example demonstrates pagination and component setup. The
component renders data; the host remains responsible for authorization and
persisting new annotations.

For each note, generate a stable UUID `annotation_id`, send `at_ms` and note
text, and optionally include `ended_at_ms` for an interval. Reuse the same ID
when retrying after a lost response. Notes are immutable: a correction is a
new annotation. The server requires a completed, stored session, an authorized
reviewer, and a point or interval within declared recording coverage. Read
existing annotations with the same reviewer scope and paginate using the
returned sequence cursor. See [annotation API details](openapi.yaml) and the
[React review guide](../sdks/react-review/README.md#load-authorized-evidence).

## Interpret the timeline

The timeline distinguishes captured ranges, gaps, and unavailable ranges.
Pending validation entries and coverage gaps are not playable. A completed
upload or playable segment does not prove continuous capture. Machine-generated
transcripts and findings include state and provenance and remain distinct from
human annotations. Reviewers should use the available capture coverage and
source context when interpreting playback.

The review flow requires the reviewer to have access to the session or its
collection and the session to remain within retention. A 403 indicates a scope
or retention authorization problem; a missing playback URL can indicate that
validation is pending, invalid, or unavailable. Check host assignment, manifest
completion, validation status, media retention, and storage access before
requesting a new URL.
