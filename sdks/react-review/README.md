# Proctoring React Review

React components for synchronized playback, coverage, and annotations. Requires React 18 or later.

- [Install React Review](https://beloai.github.io/proctoring/reference/downloads.html#install-the-sdks)
- [Embed evidence review](https://beloai.github.io/proctoring/integrate/embed-review.html)

`@beloai/proctoring-review/recording-player` exports `RecordingReviewPlayer`.
Import `@beloai/proctoring-review/recording-player.css` and mount the player
inside a Gravity UI theme. Pass review data from the TypeScript SDK's
`createRecordingReviewClient`, and connect `onRefresh` and `onCreateNote` to
your host's access issuer and the recording client. The player fetches media
from signed storage URLs and reports position in milliseconds through
`onPosition`. The root entry point continues to export `ReviewWorkspace`.

Provide `dataSources` to attach other review evidence. Each source has a stable
`id` and a localized `label`, with inline `data` or an abortable `load(signal)`.
Set `loadOnOpen: true` to defer a loader until the reviewer selects its tab.
Entries and numeric series use milliseconds from the start of the recording.
For a custom panel, return a `render` function that receives the current
position and a seek callback.

With the player focused, press Space to play or pause, Left or Right to seek
five seconds, Home or End to jump to the recording bounds, and M to toggle audio.

## Progressive review

Use a new client and a player keyed by session ID for each recording.
Pass the optional signal from the player to the SDK. This lets a seek
cancel the old window and all five metadata requests. The initial load
can use the same function with a controller owned by the host.

```tsx
async function refresh(positionMs: number, signal?: AbortSignal) {
  const full = await client.load({
    positionMs, signal,
    onMedia: preview => { if (!signal?.aborted) setData(preview) },
  })
  signal?.throwIfAborted()
  setData(full)
  return full
}
```

Abort on unmount. Clear preview data and dispose the client on final API
denial, including during the initial load. Handle other initial load errors
in the host. Pass onCreateNote only when the final result grants canComment.
Existing callers may omit onMedia and keep awaiting the complete response.
The player pauses all selected tracks during buffering. The fastest decoded
video remains visible. A temporary failure or 12-second stall permits one
automatic reload of that track. A storage 401/403 can refresh a signed URL
once per attempt. Final API 401/403 closes playback. Use the Sources tab or
Show to restore an excluded track. New translation keys include retry,
omitTrack, excluded, temporary, stalled, denied and decodeError. The
recording-player entry exports russianPlaybackStatus for those messages.
