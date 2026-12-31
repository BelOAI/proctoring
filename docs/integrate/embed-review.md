# Embed review in your application

Use the recording player for direct, bounded reads from the Proctoring API.
The host authorizes one recording at a time. Keep service and collection
tokens on the backend.

## Authorize a recording in the browser

1. Set `REVIEW_BROWSER_ORIGINS` on the API to the comma-separated HTTPS
   origins of your reviewer app, without paths or trailing slashes. In Helm,
   add that environment variable to `server.extraEnv`. Allow byte range
   requests from those origins in the media bucket's CORS policy.
2. Authenticate the reviewer on your host and check their current assignment
   on every grant request. Issue a token with `iat` and `exp` at most 900
   seconds apart. Include exactly one `reviewer` entitlement for the requested
   session and its collection. Grant `review:read` and optionally
   `review:annotate`. Set `can_comment` only for reviewers allowed to write.
3. Return `session_id`, `api_origin` (HTTPS origin without `/v1`), `access_token`,
   `expires_at` (Unix seconds), and `can_comment` from your authenticated
   host route with `Cache-Control: no-store`. Keep this response in memory.
   Never include the token in a URL or logs.

Create one client per recording. The host supplies the authenticated grant
route in this example.

```ts
import { createRecordingReviewClient, ProctoringApiError } from "@beloai/proctoring-sdk"

const client = createRecordingReviewClient(sessionId, async signal => {
  const path = "/api/review/" + encodeURIComponent(sessionId) + "/access"
  const response = await fetch(path, { signal, cache: "no-store", redirect: "error" })
  if (!response.ok) {
    throw new ProctoringApiError(response.status, "access_failed", "Could not open recording")
  }
  return response.json()
})

async function refresh(positionMs: number, signal?: AbortSignal) {
  const full = await client.load({ positionMs, signal, onMedia: setData })
  signal?.throwIfAborted()
  setData(full)
  return full
}
```

Use the host's `setData` state setter and call `refresh(0, signal)` to open
the recording. Mount `RecordingReviewPlayer` from
`@beloai/proctoring-review/recording-player` inside a Gravity UI theme.
Import `@beloai/proctoring-review/recording-player.css`. Pass the current
snapshot as `data` and `refresh` as `onRefresh`. Only attach `onCreateNote`
when the final snapshot allows comments. Await `client.annotate(note)` in
that handler. Abort pending loads, clear the snapshot and call
`client.dispose()` on exit, session change, or final API denial.

The client requests server HLS playlists through `/review/window`. It starts
with five minutes and narrows around the seek point up to four times on
`review_window_too_dense`. The server limits each window to 500 objects and
500 coverage events. Metadata uses the same accepted interval. A persistent
error means the window could not be loaded. Do not display it as a capture gap.

## Fetch review data on the backend

The loopback example below uses the paged playback and coverage endpoints
with the host's trusted token and the `ReviewWorkspace` component.

The TypeScript helper paginates all three resources. Configure the API origin
without `/v1` and retrieve the reviewer token from your server-side secret or
OIDC session service.

<<< ../../examples/docs/integrate/review.ts{ts}

Your host route should check that the logged-in reviewer is assigned to the
requested session before calling this helper. Do not accept a token from the
browser request body or expose a service token to the page.

## Render the review page

Pass data from the authenticated backend to the React component.

<<< ../../examples/docs/integrate/ReviewPage.tsx{tsx}

Mount it with the review payload your backend prepared. When a media URL
expires, fetch a fresh playback page through the backend and update the page's
data. Keep coverage gaps and unavailable ranges visible alongside playback.

See [reviewing a recording](../record/review-recording.md) for the reviewer
workflow and [evidence and media](../reference/evidence-and-media.md) for
validation and playback behavior.

## Run the example against a test deployment

Before you start, submit a synthetic session to a test API. Obtain a reviewer
token scoped to that session with `review:read` and `review:annotate`.

1. From the repository root, enter the example directory and build the app.

   ```sh
   cd examples/docs/integrate
   npm ci
   npm run build
   ```

2. Start the loopback-only app. Replace the example API URL and session UUID,
   and supply the reviewer token in your local shell. Choose a password for
   this example. The command generates a separate cookie signing key.

   ```sh
   PROCTORING_API_ORIGIN=https://proctoring.example.com \
   PROCTORING_REVIEWER_TOKEN="$REVIEWER_TOKEN" \
   DEMO_SESSION_ID=00000000-0000-4000-8000-000000000001 \
   DEMO_REVIEWER_PASSWORD=LOCAL_DEMO_PASSWORD \
   DEMO_COOKIE_SECRET="$(openssl rand -hex 32)" \
   npm start
   ```

3. Open `http://127.0.0.1:4173`, sign in with the demo password, and enter the
   assigned session UUID. Verify validated media plays. Select **Save note**
   in the review workspace and confirm the note appears in **Review log**.

Use your platform's authenticated reviewer session and assignment lookup when
adapting this loopback example to your host application.
