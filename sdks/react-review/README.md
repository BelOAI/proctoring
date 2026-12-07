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
