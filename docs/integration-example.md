# Runnable host integration example

This example shows a host boundary around the toolkit: the issuer creates
separate participant, reviewer, and projection grants; the assessment page
opens the desktop using an entitlement-specific deep link; the host backend
loads reviewer data; and a projection worker consumes the durable change feed.
It uses the TypeScript SDK and requires Node.js 22 or newer.

## Build and install the SDK as a consumer

From the repository root, pack the SDK and install that archive into a clean
temporary consumer directory. This exercises the package contents and import
entry point without relying on workspace module resolution.

```sh
mkdir -p /tmp/proctoring-host-example
(cd sdks/typescript && npm pack --pack-destination /tmp/proctoring-host-example)
cd /tmp/proctoring-host-example
npm init -y
npm install ./beloai-proctoring-sdk-0.1.0.tgz
node --input-type=module -e 'import { createProctoringClient } from "@beloai/proctoring-sdk"; if (typeof createProctoringClient !== "function") process.exit(1); console.log("SDK import ok")'
```

Copy `examples/host-integration.mjs` from the repository into this consumer
directory. The example imports the installed package and uses only Node built-in
modules otherwise.

## Issue distinct role grants

Use the issuer hook from [platform integration](platform-integration.md#configure-the-issuer-and-map-your-assessment)
to derive claims from the authenticated subject and current authorization
records. Return one role's claim per access token:

| Principal | Entitlement kind | Typical scopes | Token use |
| --- | --- | --- | --- |
| Participant | `participant` | `session:create`, `session:write`, `evidence:write` | Desktop admission; the host page does not receive or persist the resulting session credential. |
| Reviewer | `reviewer` | `review:read`, optionally `review:annotate` | Host backend loads playback, coverage, and annotations. |
| Projection worker | `service` | `projection:read` | Backend-only durable change-feed consumer. |

Keep review and service grants away from the participant token. The issuer
must include the API audience, `sub`, `exp`, and signing key ID. The API
validates the signed access token and entitlement; the host remains responsible
for eligibility and assignment policy. See [the full claim contract](oidc-claims.md).

## Link the participant to the desktop

After the participant signs in to the host application and passes eligibility
checks, link to the installed desktop:

```html
<a href="proctoring://launch?entitlement_id=assignment-opaque-id">Start recording</a>
```

URL-encode the entitlement ID when building the link. The desktop performs
system-browser OIDC login and admission. If a custom participant client calls
admission itself, persist a UUID idempotency key before the first request and
reuse it after a timeout or lost response. Never put bearer tokens or session
credentials into the deep link, query string, browser storage, or logs.

## Load review data on the host backend

Set `PROCTORING_API_ORIGIN` to the HTTPS API origin without `/v1`, and provide
the reviewer token through your secret manager as `PROCTORING_REVIEWER_TOKEN`.
Run the example with a session UUID:

```sh
PROCTORING_API_ORIGIN=https://proctoring.example.com \
PROCTORING_REVIEWER_TOKEN="$REVIEWER_TOKEN" \
node host-integration.mjs review 00000000-0000-4000-8000-000000000001
```

The command paginates playback objects, coverage, and annotations, then writes
their authorized metadata to stdout as JSON. Signed playback URLs are
short-lived credentials: do not persist this output or send it to logs. In a
real application, return the prepared data only to the authenticated reviewer
page, render it with [React review](../sdks/react-review/README.md), and reload
playback pages when their URLs expire.

## Consume projection events

Set `PROCTORING_API_ORIGIN`, `PROCTORING_PROJECTION_TOKEN`, and
`PROCTORING_COLLECTION_ID`. The example polls the HTTP feed and prints a page
and its next cursor:

```sh
PROCTORING_API_ORIGIN=https://proctoring.example.com \
PROCTORING_PROJECTION_TOKEN="$PROJECTION_TOKEN" \
PROCTORING_COLLECTION_ID=00000000-0000-4000-8000-000000000002 \
node host-integration.mjs projection 0
```

The sample reports the cursor to stdout and does not claim to persist it. In a
production consumer, apply events idempotently and commit the page effects and
`next_cursor` together in one database transaction. On restart, call the HTTP
feed from the last committed cursor. WebSocket delivery is optional; recover
through HTTP after disconnects or overload. Keep the projection token only in
the backend.

## Example file

The small executable lives at [`examples/host-integration.mjs`](../examples/host-integration.mjs).
It intentionally leaves host-specific OIDC acquisition, database persistence,
web routing, and identity-provider configuration to the integrating platform.
