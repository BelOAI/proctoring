# Review a recording

Review happens in the organizer's host application. The Proctoring desktop app
is for participants. It does not provide reviewer playback. A reviewer needs a
valid token scoped to the session or its collection with `review:read`. Add
`review:annotate` only when the reviewer may save notes. Keep reviewer tokens
on the trusted host backend.

## Confirm the session is ready

Wait until the participant's **Session submitted** receipt is recorded. A
completed upload receipt confirms stored evidence. It does not mean every media
object is ready to play. The server validates each object separately. Request
playback with `GET /v1/sessions/{session_id}/playback` using the reviewer token.
Only objects with a valid media status and a non-null signed URL are playable.
Pending, invalid, and unavailable objects remain visible without a URL.

Playback URLs are short-lived and may expire before a review is complete.
Reload the playback data through the host backend to obtain fresh URLs. Do not
log or expose access tokens or signed media URLs to participant devices.

## Play the recording and inspect coverage

1. Open the recording in the host application.
2. In **Recording sources**, choose the sources to review. In React Review,
   select **Play playback** to play them in sync.
3. Move the timeline to the interval you want to inspect. Review which sources
   are captured, missing, or unavailable at that time.

The host can also load persisted transcripts and automated findings. These
machine results carry explicit states and provenance and are separate from
human review notes. They are not a human adjudication.

## Add a review note

You need the `review:annotate` scope to save a note. In React Review:

1. Move the timeline to the point you want to annotate. To select an interval,
   select **Mark note interval**, then press Enter on the timeline at the
   start and end points.
2. Enter a description and select **Save note**.
3. Verify that **Note saved.** appears and the entry is in **Review log**.
   Select the entry to return to its point or interval.

![React Review shows synthetic video, the session timeline, and a saved human note](/images/review-annotation.png)

*The reviewer saved a note in the same synthetic session used in the recording walkthrough.*

Saved notes are immutable. To correct a note, add a new one. See [embed evidence
review](../integrate/embed-review.md) for host-side authorization and retry
behavior.

## Troubleshoot missing playback

Check reviewer assignment and token scope first. Then verify that the session
manifest completed, media validation finished, retention has not expired, and
the object store and browser can reach the signed URL host. A 403 means the
reviewer is not authorized for that session or collection, or retention has
expired. Missing URLs on individual entries can mean validation is pending or
failed. See [deployment troubleshooting](../operate/operate-and-recover.md) and
the [API contract](../openapi.yaml).
