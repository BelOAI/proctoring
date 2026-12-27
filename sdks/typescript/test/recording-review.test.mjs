import assert from "node:assert/strict";
import test from "node:test";
import { createRecordingReviewClient, ProctoringApiError } from "../src/index.ts";

const origin = "https://proctoring.example.test";
const session = "f6000c99-c2b9-4a1d-91f2-4a19a74b7117";
const access = (token, canComment = true) => ({
  session_id: session,
  api_origin: origin,
  access_token: token,
  expires_at: Math.floor(Date.now() / 1000) + 900,
  can_comment: canComment,
});

test("review reads share a renewal and annotation retries preserve identity", async () => {
  let grants = 0;
  const writes = [];
  const client = createRecordingReviewClient(session, async () => access(`token-${++grants}`),
    async (input, init) => {
      const url = new URL(input);
      const headers = new Headers(init.headers);
      const token = headers.get("Authorization");
      assert.equal(init.credentials, "omit");
      assert.equal(init.redirect, "error");
      assert.equal(url.origin, origin);
      assert(url.pathname.startsWith(`/v1/sessions/${session}/`));
      if (init.method === "POST") {
        writes.push(JSON.parse(init.body));
        return token === "Bearer token-2" ? Response.json({}, { status: 401 }) : Response.json(writes.at(-1));
      }
      return token === "Bearer token-1" ? Response.json({}, { status: 401 }) : Response.json({ items: [] });
    });
  await client.load({ reauthorize: true });
  assert.equal(grants, 2);
  const annotation = { annotation_id: crypto.randomUUID(), at_ms: 42, text: "Synthetic note" };
  assert.deepEqual(await client.annotate(annotation), annotation);
  assert.deepEqual(writes, [annotation, annotation]);
  assert.equal(grants, 3);
  client.dispose();
  await assert.rejects(client.load(), { name: "AbortError" });
});

test("read-only, wrong-recording, and withdrawn grants stop requests", async () => {
  let next = access("read-only", false);
  let denied = false;
  let calls = 0;
  const client = createRecordingReviewClient(session, async () => {
    if (denied) throw new ProctoringApiError(403, "forbidden", "Access withdrawn");
    return next;
  }, async () => {
    calls++;
    return Response.json({ items: [] });
  });
  await client.load();
  await assert.rejects(client.annotate({ annotation_id: crypto.randomUUID(), at_ms: 0, text: "Denied" }), { status: 403 });
  assert.equal(calls, 6);
  next = { ...next, session_id: crypto.randomUUID() };
  await assert.rejects(client.load({ reauthorize: true }), /Invalid recording review access/);
  denied = true;
  await assert.rejects(client.load({ reauthorize: true }), { status: 403 });
  assert.equal(calls, 6);
});

test("long seeks bound every request and renewed read-only grants cancel a pending note", async () => {
  const urls = [];
  let renewals = 0, writes = 0;
  const client = createRecordingReviewClient(session, async () => access("short", ++renewals === 1),
    async (input, init) => {
      if (init.method === "POST") {
        writes++;
        return Response.json({}, { status: 401 });
      }
      const url = new URL(input);
      urls.push(url);
      return Response.json(url.pathname.endsWith("/window") ?
        { objects: [], playlists: [], coverage: [], duration_ms: 14400000 } : { items: [] });
    });
  const data = await client.load({positionMs: 10800000});
  assert.equal(data.duration_ms, 14400000);
  assert.equal(urls.length, 6);
  for (const url of urls) {
    assert.equal(url.searchParams.get("start_ms"), "10740000");
    assert.equal(url.searchParams.get("end_ms"), "11040000");
    assert(!url.pathname.endsWith("/playback"));
  }
  await assert.rejects(client.annotate({annotation_id:crypto.randomUUID(),at_ms:5,text:"test"}),{status:403});
  assert.equal(writes, 1);
  client.dispose();
});

test("media is usable while notes wait and stale responses cannot publish a preview", async () => {
  const notes = Promise.withResolvers();
  const early = Promise.withResolvers();
  const window = { objects: [], playlists: [], coverage: [], duration_ms: 420000 };
  const client = createRecordingReviewClient(session, async () => access("early"), async url => {
    if (new URL(url).pathname.endsWith("/annotations")) return notes.promise;
    return Response.json(new URL(url).pathname.endsWith("/window") ? window : { items: [] });
  });
  const done = client.load({ positionMs: 75000, onMedia: early.resolve });
  const media = await early.promise;
  assert.equal(media.metadataPending, true);
  assert.equal(media.canComment, false);
  assert.deepEqual(media.interval, { startMs: 15000, endMs: 315000 });
  notes.resolve(Response.json({ items: [{ at_ms: 77777 }] }));
  const full = await done;
  assert.deepEqual(full.annotations, [{ at_ms: 77777 }]);
  assert.equal(full.canComment, true);
  client.dispose();

  const late = Promise.withResolvers();
  const started = Promise.withResolvers();
  const stale = createRecordingReviewClient(session, async () => access("stale"), async url => {
    if (!new URL(url).pathname.endsWith("/window")) return Response.json({ items: [] });
    started.resolve();
    return late.promise; // deliberately ignore AbortSignal in the transport
  });
  const controller = new AbortController();
  let emitted = 0;
  const result = stale.load({ signal: controller.signal, onMedia: () => emitted++ });
  await started.promise;
  controller.abort();
  late.resolve(Response.json(window));
  await assert.rejects(result, { name: "AbortError" });
  assert.equal(emitted, 0);
  stale.dispose();
});
