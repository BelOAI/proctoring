# Sync session changes into your platform

The HTTP change feed is the durable source for a host projection. A page's
`next_cursor` means the feed was scanned through that position. Apply its events
and save the cursor in one database transaction, including when the page has
no events.

The Python sample uses SQLite so its transaction boundary is executable. It
stores each event under `(collection_id, cursor)` and advances that
collection's cursor in the same commit:

<<< ../../examples/docs/integrate/projection.py{py}

Install the published v0.1.7 Python wheel in the service’s virtual environment.

```sh
python -m pip install \
  https://github.com/BelOAI/proctoring/releases/download/v0.1.7/beloai_proctoring_sdk-0.1.7-py3-none-any.whl#sha256=95f04f3958c09df8138e1f1ee3a65f8937042c42afb65843cf90f9da641f6d0f
```

Set the collection-scoped service token and database path in the backend environment for each run.

```sh
PROCTORING_API_ORIGIN=https://proctoring.example.com \
PROCTORING_PROJECTION_TOKEN="$PROJECTION_TOKEN" \
PROCTORING_COLLECTION_ID=00000000-0000-4000-8000-000000000002 \
PROJECTION_DB=/var/lib/host/projection.sqlite3 \
python projection.py
```

For a production service, use your platform's managed database and keep event
application and cursor update transactional. Apply events idempotently by
collection and cursor. When you do not recognize an event type, preserve the
cursor progress while recording or ignoring that event according to your
platform's migration policy. Use `session.admitted` and its opaque
`host_reference` to correlate a session. Keep storage completion, media
validation, and review status as separate values.

The WebSocket feed can reduce notification delay, but delivery is best effort.
Persist only after the consuming transaction commits. If the connection closes
or the client falls behind, call the HTTP feed using your last committed cursor
and resume from that cursor. Do not put the service token in a WebSocket URL.

See [API reference](../reference/api.md) for page shape and limits.
Run the same transaction and restart checks with the [host example smoke](../../examples/docs/integrate/smoke.sh).
