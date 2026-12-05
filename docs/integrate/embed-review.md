# Embed review in your application

Load reviewer-authorized playback, coverage, and annotations in your host
backend. Pass the resulting data to the reviewer page through your authenticated
host session. The access token belongs on the backend; the browser receives
only the authorized review payload and short-lived media URLs.

## Fetch review data on the backend

The TypeScript helper paginates all three resources. Configure the API origin
without `/v1` and retrieve the reviewer token from your server-side secret or
OIDC session service:

<<< ../../examples/docs/integrate/review.ts{ts}

Your host route should check that the logged-in reviewer is assigned to the
requested session before calling this helper. Do not accept a token from the
browser request body or expose a service token to the page.

## Render the review page

This React component receives data returned by your authenticated backend. It
does not make API calls or accept an access token:

<<< ../../examples/docs/integrate/ReviewPage.tsx{tsx}

Mount it with the review payload your backend prepared. When a media URL
expires, fetch a fresh playback page through the backend and update the page's
data. Keep coverage gaps and unavailable ranges visible; an absent playable
object does not establish that nothing happened.

See [reviewing a recording](../record/review-recording.md) for the reviewer
workflow and [evidence and media](../reference/evidence-and-media.md) for
validation and playback behavior.

To run the backend, browser app, and note write together against localhost or a
test API, follow the [runnable host review app](../../examples/docs/integrate/README.md).
