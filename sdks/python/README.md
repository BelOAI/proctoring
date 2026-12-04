# Python SDK

The async `httpx` client supports Python 3.11 or newer. Install a pinned
wheel from a compatible release when available, or run
`python -m pip install ./sdks/python` from the repository root.
[Release artifacts](../../docs/releasing.md)

Pass the API origin **without** `/v1`. The client appends that prefix.
Provide the current host access token, and close the client when finished.
This example uses a UUID you have already persisted for one admission.

```python
from proctoring_sdk import ProctoringClient


async def open_recording(api_origin, participant_token, entitlement_id, admission_request_id):
    client = ProctoringClient(api_origin, participant_token)
    try:
        admission = await client.admit(entitlement_id, admission_request_id)
        snapshot = await client.session(admission.session_id, admission.credential)
        return admission, snapshot
    finally:
        await client.aclose()
```

Reuse the UUID for a retry and protect the returned credential. The desktop
already performs this flow for participants. For a long-running backend,
refresh the host token with your identity provider before its expiry.

`upload_evidence` streams a finalized file to its scoped S3-compatible URL and
asks the API to verify its receipt. Call `complete_manifest` after all expected
objects are verified, including explicit coverage gaps. Objects above 8 MiB use
`start_multipart` and `multipart_parts` to recover provider-confirmed chunks.
Split the same local bytes into 8 MiB chunks, calculate standard Base64 MD5 per
chunk, then use `upload_multipart_part` and `complete_multipart`. Retried part
numbers must use the same bytes and digest. The service confirms per-part MD5,
provider ETags, and total size; the whole-file SHA-256 remains the client
declaration. Single-PUT uploads remain available for objects through 8 MiB.

Use `create_annotation` and `annotations` for immutable human notes. Reuse the
same `annotation_id` after a lost response so the server returns the original
note without duplicating it.

The host remains responsible for OIDC token acquisition, entitlement policy,
durable projection cursor commits and retry policy. The [OpenAPI specification](../../docs/openapi.yaml) defines the wire contract.

`watch_changes(collection_id, connect, after=...)` yields best-effort WebSocket
pages. Pass a connector that sends the provided `Authorization` header during
the handshake; the SDK does not add a WebSocket dependency or place credentials
in the URL. The SDK validates collection identity and strictly increasing
event cursors on both HTTP and WebSocket pages. For example, adapt the WebSocket
library used by the host service:

```python
from websockets.asyncio.client import connect

def authenticated_connect(url, headers):
    return connect(url, additional_headers=headers)

async for page in client.watch_changes(collection_id, authenticated_connect, after=last_committed):
    await projection.apply_and_commit(page.collection_id, page.items, page.next_cursor)
```

Implement `apply_and_commit` in the host so the page changes and
`page.next_cursor` commit in a single database transaction. If a connection ends,
recover missed changes with `client.changes(collection_id, after=last_committed)`
and then reconnect from the last durable cursor. The WebSocket is a best-effort
notification/delivery path; the HTTP change feed remains authoritative.

`src/proctoring_sdk/generated/openapi_models.py` contains Pydantic models
generated from that contract. The higher-level client currently retains its
hand-written request and response wrappers while the generated model surface
is reviewed for behavioral compatibility. Run `scripts/generate-contracts.sh`
at the repository root after editing the API; CI runs
`scripts/check-contracts.sh` to catch stale generated artifacts. Generator
versions and flags are pinned in those scripts.

`await client.capabilities(session_id, credential)` returns the admitted
operation scopes, capture-policy version, and immutable recording, upload, and
retention deadlines. The `changes()` HTTP response is validated as a
`ChangePage`, like other SDK response models.

Live view uses `acquire_live_publisher`, `renew_live_publisher`, and
`release_live_publisher` with the admitted session credential. Release removes
the server-side participant and can be retried for the same publisher lease.

See [custom platform integration](../../docs/platform-integration.md) for
token roles and collection authorization.
