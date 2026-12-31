# Review a recording

Review happens in the organizer's host application. The Proctoring desktop app
is for participants. It does not provide reviewer playback. A reviewer needs a
valid token scoped to the session or its collection with `review:read`. Add
`review:annotate` only when the reviewer may save notes. Keep collection and
service tokens on the host backend. The [recording player](../integrate/embed-review.md)
uses a short-lived browser grant for exactly one recording.

## Review synchronized tracks

Open **Sources**, select the tracks and press **Play**. When seeking, the
player displays ready frames immediately. Audio and the timeline wait until
all selected tracks can play together. A stalled track retries automatically.
If it still fails, choose **Retry** or **Continue without this track**.
Select **Show** to restore an excluded track.

The **Review log** shows when local analysis paused or recovered in stages.
These technical intervals describe detector availability. A camera or screen
can continue recording during an analysis pause. Server samples, capture
gaps, automated findings and human notes appear as separate entries.

The recording player loads a time window around each seek. A dense window
may shrink to keep all sources in sync. A final API denial closes the player.
If a window still fails, refresh it or check access with the organizer.

## Review while capture and upload progress

Review can begin after capture starts, before the participant sees the
**Session submitted** receipt. The backend example uses **ReviewWorkspace**.
Request playback and coverage with
`GET /v1/sessions/{session_id}/playback` and
`GET /v1/sessions/{session_id}/coverage` using a host-side reviewer token scoped
to the session or its collection. Only provider-verified objects with valid
media validation receive a short-lived signed playback URL. Registered objects
that are still uploading or validating appear as pending coverage. Gaps and
unavailable intervals come from durable capture events; an interval the API
has not received is not inferred to be missing.

Keep reviewer tokens on the trusted host backend. Refresh both endpoints while
capture is active to update the workspace and obtain fresh signed URLs. The
React Review SDK exports `watchReviewWorkspace`, which runs a caller-provided
loader every five seconds by default and returns a stop function. The
`examples/docs/integrate/review.ts` helper shows how to use it with paged API
reads. The host should stop refreshing when the reviewer leaves the session.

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

You need the `review:annotate` scope to save a note, and the session must have
finished uploading. In React Review:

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

Check reviewer assignment and token scope first. Then verify retention has not
expired, registered evidence is visible in coverage, media validation passed,
and the browser can reach the signed URL host. A 403 means the reviewer is not
authorized for that session or collection, or retention has expired. Pending
coverage means bytes or validation are still outstanding; an unavailable range
or capture gap is reported by the recorder. See [deployment troubleshooting](../operate/operate-and-recover.md)
and the [API contract](../openapi.yaml).
