# Host review app example

This is a local-only host application. Its backend authenticates the demo
reviewer, checks a single allowed session UUID, calls the toolkit API with a
reviewer token from the server environment, and serves review data and note
writes through same-origin routes. The browser never receives the toolkit
token. The local password/cookie flow is a runnable stand-in; replace it with
your platform's OIDC session middleware and assignment lookup before deploying.

## Repeatable clean smoke

From this directory, run:

```sh
./smoke.sh
```

The script copies sources to a temporary directory, performs `npm ci` from the
lockfile with the public v0.1.4 TypeScript and React tarballs, installs the
public v0.1.4 Python wheel into a fresh virtual environment, builds and
typechecks the app, then runs backend auth/review/annotation and projection
cursor checks against a local synthetic API. It contacts no live toolkit API.

## Run against your test deployment

After approving a test participant recording, install and build from this
directory:

```sh
npm ci
npm run build
```

Start the host with a reviewer token issued for the chosen session. Keep the
token only in the backend environment. Bind is fixed to `127.0.0.1`; the demo
password and 32-byte cookie secret are local-only authentication values.

```sh
PROCTORING_API_ORIGIN=https://proctoring.example.com \
PROCTORING_REVIEWER_TOKEN="$REVIEWER_TOKEN" \
DEMO_SESSION_ID=00000000-0000-4000-8000-000000000001 \
DEMO_REVIEWER_PASSWORD='choose-a-local-demo-password' \
DEMO_COOKIE_SECRET="$(openssl rand -hex 32)" \
npm start
```

Open `http://127.0.0.1:4173`, sign in with the local demo password, and enter
the configured session UUID. The server rejects other session IDs. Notes are
sent to the backend and written with the reviewer token; the browser sends
only the stable annotation UUID, text, and time range. The toolkit API still
checks that token's reviewer entitlement.

Do not expose this sample server to a network or use its demo password flow in
production. Integrate your own reviewer authentication and session assignment
checks at the same backend boundary.
