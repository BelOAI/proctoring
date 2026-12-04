# TypeScript SDK

`@beloai/proctoring-sdk` is the host-facing API client. Install a pinned
package from GitHub Packages (configure `@beloai:registry=https://npm.pkg.github.com`
and authenticate for package access), or install the matching release tarball
when available. From a source checkout, build and pack it with
`(cd sdks/typescript && npm install && npm pack)`, then install the resulting
tarball in your application. [Release artifacts](../../docs/releasing.md)

Pass the API origin **without** `/v1`. The client appends that prefix. Its
async token provider supplies the current OIDC access token for host calls.
For a trusted custom participant client, persist the UUID request ID before
calling this function and reuse it on retry.

```ts
import { createProctoringClient } from "@beloai/proctoring-sdk";

export async function openRecording(
  apiOrigin: string,
  getParticipantToken: () => Promise<string>,
  entitlementId: string,
  admissionRequestId: string,
) {
  const client = createProctoringClient(apiOrigin, getParticipantToken);
  const { session_id, credential } = await client.admit(entitlementId, admissionRequestId);
  const session = await client.session(session_id, credential);
  const capabilities = await client.capabilities(session_id, credential);
  return { session, capabilities, credential };
}
```

The installed desktop already handles this admission flow. If you call it
yourself, protect the returned session credential and keep it out of logs.

`capabilities` returns the operation scopes and capture-policy version and
recording, upload, and retention deadlines bound to the signed entitlement at
admission. Treat those values as authoritative for this session.

The SDK can register and upload one finalized object with `uploadEvidence`,
then close capture/storage using `completeManifest`. Supply the exact object
IDs and coverage ranges; include `gap` and `unavailable` ranges explicitly.
`uploadEvidence` uses one presigned PUT for objects through 8 MiB. For larger
objects, call `startMultipart`, reconcile the returned `parts` against your
durable local file, then for each missing 8 MiB chunk calculate its Base64 MD5,
call `uploadMultipartPart`, and finish with `completeMultipart`. `multipartParts`
can resume after a restart; part number, size, and digest must remain identical
on retry. The server confirms per-part Content-MD5/ETags and final byte count;
the registered whole-file SHA-256 remains the client declaration. The manifest
receipt reports media validation and review as separate states.

Use `createAnnotation` and `annotations` for human notes. `ReviewWorkspace`
passes a client-generated stable annotation UUID to `onCreateNote`, so a lost
response can retry the same immutable note.

The [OpenAPI specification](../../docs/openapi.yaml) defines the wire contract. The package
uses generated TypeScript OpenAPI models in `src/generated/openapi.ts`; request
helpers in `src/index.ts` remain hand-written. Regenerate after contract changes
with `npm run contract:generate`, and run `npm run contract:check` to detect
drift. CI runs the drift check and type-checks the SDK. The package does not
implement desktop OIDC, capture, playback URL issuance, or annotations storage.

`watchChanges(collectionId, factory, after, limit)` consumes best-effort
`/v1/changes/ws` pages. The injected factory must authenticate the handshake
with the supplied `Authorization` value; the SDK never puts credentials in the
URL. The SDK validates collection and cursor ordering on both HTTP and socket
pages. It buffers at most eight socket pages; if the consumer falls behind, the
iterator closes with an overload error so the host can resume from its last
committed cursor through the durable HTTP feed. A Node application can adapt
its chosen WebSocket library to this factory.
The browser `WebSocket` API cannot set an Authorization header, so browser
applications should poll `changes()` unless their trusted backend supplies a
header-authenticated socket transport. After applying a page transactionally,
persist `page.next_cursor`. On disconnect, recover with `changes(collectionId,
lastCommittedCursor)`, then reconnect using that same committed cursor if any
page was only partially applied. The WebSocket is a notification and delivery
optimization; the durable HTTP feed is the recovery source.

Live view exposes `acquireLivePublisher`, `renewLivePublisher`, and
`releaseLivePublisher` with the admitted session credential. Release removes
the server-side publisher participant and can be retried with the same lease.

See [custom platform integration](../../docs/platform-integration.md) for
role-specific tokens and projection cursor commits.
