# Embed review in your application

Load reviewer-authorized playback, coverage, and annotations in your host
backend. Pass the resulting data to the reviewer page through your authenticated
host session. Keep the access token on the backend. Send the browser the
authorized review payload and short-lived media URLs.

## Fetch review data on the backend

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
