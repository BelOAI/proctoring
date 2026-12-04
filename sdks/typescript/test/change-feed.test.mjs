import assert from "node:assert/strict";
import { setImmediate as nextTurn } from "node:timers/promises";
import test from "node:test";
import { createProctoringClient, ProctoringApiError } from "../src/index.ts";

const collectionId = "collection-1";

function page(cursors, { collection = collectionId, nextCursor = cursors.at(-1) ?? 0 } = {}) {
  return {
    collection_id: collection,
    items: cursors.map(cursor => ({
      cursor,
      session_id: `session-${cursor}`,
      revision: 1,
      event_type: "session.admitted",
      payload: { revision: 1 },
    })),
    next_cursor: nextCursor,
  };
}

function clientWithResponse(payload) {
  return createProctoringClient("https://proctoring.example", async () => "host-token", async () =>
    new Response(JSON.stringify(payload), { status: 200, headers: { "content-type": "application/json" } }));
}

class FakeSocket {
  readyState = 1;
  listeners = new Map();
  closeCode;
  closeReason;

  addEventListener(type, listener) {
    const listeners = this.listeners.get(type) ?? new Set();
    listeners.add(listener);
    this.listeners.set(type, listeners);
  }

  removeEventListener(type, listener) {
    this.listeners.get(type)?.delete(listener);
  }

  emit(type, event) {
    for (const listener of this.listeners.get(type) ?? []) listener(event);
  }

  sendPage(value) {
    this.emit("message", { data: JSON.stringify(value) });
  }

  close(code = 1000, reason = "") {
    this.closeCode = code;
    this.closeReason = reason;
    this.readyState = 3;
    this.emit("close", {});
  }
}

async function startWatcher(socket, { after = 0 } = {}) {
  let url;
  let authorization;
  const client = createProctoringClient("https://proctoring.example", async () => "host-token");
  const iterator = client.watchChanges(collectionId, (value, header) => {
    url = value;
    authorization = header;
    return socket;
  }, after)[Symbol.asyncIterator]();
  const waiting = iterator.next();
  await nextTurn();
  assert.ok(url);
  return { client, iterator, waiting, get url() { return url; }, get authorization() { return authorization; } };
}

test("HTTP changes validates collection, page shape, and cursor bounds", async () => {
  const valid = clientWithResponse(page([4, 7]));
  const result = await valid.changes(collectionId, 3, 10);
  assert.deepEqual(result.items.map(item => item.cursor), [4, 7]);

  for (const invalid of [
    page([4], { collection: "another-collection" }),
    { collection_id: collectionId, items: "not-an-array", next_cursor: 4 },
    page([], { nextCursor: 4 }),
    page([4, 4], { nextCursor: 4 }),
    page([8], { nextCursor: 7 }),
  ]) {
    await assert.rejects(clientWithResponse(invalid).changes(collectionId, 3, 10), error =>
      error instanceof ProctoringApiError && error.status === 502 && error.code === "invalid_change_page");
  }
});

test("WebSocket rejects a page that repeats an already delivered cursor", async () => {
  const socket = new FakeSocket();
  const watcher = await startWatcher(socket, { after: 3 });
  assert.match(watcher.authorization, /^Bearer /);
  assert.match(watcher.url, /after=3/);

  socket.sendPage(page([4]));
  assert.equal((await watcher.waiting).value.items[0].cursor, 4);

  socket.sendPage(page([4]));
  await assert.rejects(watcher.iterator.next(), error =>
    error instanceof ProctoringApiError && error.status === 502 && error.code === "invalid_change_page");
});

test("slow WebSocket consumer gets a recoverable overload error at the bounded buffer", async () => {
  const socket = new FakeSocket();
  const watcher = await startWatcher(socket, { after: 10 });

  for (let cursor = 11; cursor <= 19; cursor++) socket.sendPage(page([cursor]));

  await assert.rejects(watcher.waiting, error =>
    error instanceof ProctoringApiError
      && error.status === 502
      && error.code === "change_feed_overloaded"
      && error.message.includes("last committed cursor"));
  assert.equal(socket.closeCode, 1013);
  assert.match(socket.closeReason, /consumer is behind/);
});

test("admission advertises mandatory live viewing only when the client opts in", async () => {
  const headers = [];
  const client = createProctoringClient("https://proctoring.example", async () => "host-token", async (_url, init) => {
    headers.push(new Headers(init.headers));
    return Response.json({}, { status: 201 });
  });
  await client.admit("entitlement", "first");
  await client.admit("entitlement", "second", { supportsRequiredLiveViewing: true });
  assert.equal(headers[0].get("x-proctoring-live-policy"), null);
  assert.equal(headers[1].get("x-proctoring-live-policy"), "1");
});

test("live media consent uses the participant credential and pinned policy version", async () => {
  const requests = [];
  const client = createProctoringClient(
    "https://proctoring.example",
    async () => "host-token",
    async (input, init) => {
      requests.push({ url: String(input), ...init });
      if (init.method === "POST") {
        return new Response(JSON.stringify({
          session_id: "session-1",
          source: "microphone",
          policy_version: 3,
          accepted_at_ms: 1_700_000_000_000,
        }), { status: 200, headers: { "content-type": "application/json" } });
      }
      return new Response(null, { status: 204 });
    },
  );

  const receipt = await client.consentLiveMediaSource("session-1", "session-credential", {
    source: "microphone",
    policy_version: 3,
  });
  assert.equal(receipt.policy_version, 3);
  assert.equal(requests[0].url, "https://proctoring.example/v1/sessions/session-1/live-view/consents");
  assert.equal(requests[0].headers.Authorization, "Bearer session-credential");
  assert.deepEqual(JSON.parse(requests[0].body), { source: "microphone", policy_version: 3 });

  await client.revokeLiveMediaConsent("session-1", "microphone", "session-credential");
  assert.equal(requests[1].method, "DELETE");
  assert.equal(requests[1].url, "https://proctoring.example/v1/sessions/session-1/live-view/consents/microphone");
  assert.equal(requests[1].headers.Authorization, "Bearer session-credential");
  assert.equal(requests[1].body, undefined);
});

test("review annotation SDK preserves an interval selected on the timeline", async () => {
  let request;
  const annotation = {
    annotation_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
    session_id: "session-1",
    sequence: 3,
    at_ms: 12_000,
    ended_at_ms: 18_000,
    text: "Check this interval",
    created_at: 1_700_000_000,
  };
  const client = createProctoringClient("https://proctoring.example", async () => "review-token", async (url, init) => {
    request = { url: String(url), ...init };
    return new Response(JSON.stringify(annotation), { status: 201, headers: { "content-type": "application/json" } });
  });

  assert.deepEqual(await client.createAnnotation("session-1", {
    annotation_id: annotation.annotation_id,
    at_ms: annotation.at_ms,
    ended_at_ms: annotation.ended_at_ms,
    text: annotation.text,
  }), annotation);
  assert.equal(request.url, "https://proctoring.example/v1/sessions/session-1/annotations");
  assert.deepEqual(JSON.parse(request.body), {
    annotation_id: annotation.annotation_id,
    at_ms: 12_000,
    ended_at_ms: 18_000,
    text: "Check this interval",
  });
});
