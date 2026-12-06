import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createServer } from "node:http";
import { promisify } from "node:util";
import { createHostServer } from "./.server-build/server.js";

const execFileAsync = promisify(execFile);

const sessionId = "00000000-0000-4000-8000-000000000001";
const collectionId = "00000000-0000-4000-8000-000000000002";
let seenBearer = false;
const projectionRequests = [];
const api = createServer(async (req, res) => {
  if (req.headers.authorization === "Bearer test-only-reviewer-token") seenBearer = true;
  const url = new URL(req.url, "http://localhost");
  const path = url.pathname;
  let body;
  if (path.endsWith("/playback")) body = { items: [], next_object_id: null };
  else if (path.endsWith("/coverage")) body = { items: [], next_index: null };
  else if (path.endsWith("/annotations") && req.method === "GET") body = { items: [], next_sequence: null };
  else if (path.endsWith("/annotations") && req.method === "POST") {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const input = JSON.parse(Buffer.concat(chunks).toString());
    body = { ...input, session_id: sessionId, sequence: 1, created_at: 1 };
  } else if (path === "/v1/changes") {
    const after = Number(url.searchParams.get("after"));
    projectionRequests.push(after);
    const next = after === 0 ? 5 : 9;
    body = { collection_id: collectionId, next_cursor: next, items: [
      { cursor: next, session_id: sessionId, revision: after === 0 ? 1 : 2, event_type: "session.updated", payload: {} },
    ] };
  }
  else { res.writeHead(404); res.end(); return; }
  res.writeHead(200, { "content-type": "application/json" });
  res.end(JSON.stringify(body));
});

async function listen(server) {
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  return server.address().port;
}
async function close(server) { await new Promise((resolve) => server.close(resolve)); }

const apiPort = await listen(api);
const host = createHostServer({
  apiOrigin: `http://127.0.0.1:${apiPort}`,
  reviewerToken: "test-only-reviewer-token",
  reviewerPassword: "synthetic-local-password",
  cookieSecret: "test-only-cookie-secret-which-is-long-enough",
  sessionId,
});
const hostPort = await listen(host);
const origin = `http://127.0.0.1:${hostPort}`;
try {
  const home = await fetch(origin);
  assert.equal(home.status, 200);
  const html = await home.text();
  assert.match(html, /Host review example/);
  const scriptPath = html.match(/src="([^"]+\.js)"/)?.[1];
  assert.ok(scriptPath, "production React bundle missing from host page");
  assert.equal((await fetch(new URL(scriptPath, origin))).status, 200);

  const denied = await fetch(`${origin}/api/review/${sessionId}`);
  assert.equal(denied.status, 401);
  assert.equal(seenBearer, false, "unauthenticated browser request reached toolkit API");

  const login = await fetch(`${origin}/api/login`, {
    method: "POST", headers: { origin, "content-type": "application/json" },
    body: JSON.stringify({ password: "synthetic-local-password" }),
  });
  assert.equal(login.status, 204);
  const cookie = login.headers.get("set-cookie").split(";")[0];
  assert.match(login.headers.get("set-cookie"), /HttpOnly/);
  const review = await fetch(`${origin}/api/review/${sessionId}`, { headers: { cookie } });
  assert.equal(review.status, 200);
  const reviewPayload = await review.json();
  assert.deepEqual(reviewPayload, { objects: [], coverage: [], annotations: [] });
  assert.equal(JSON.stringify(reviewPayload).includes("test-only-reviewer-token"), false, "review token crossed into browser response");
  assert.equal(seenBearer, true, "backend did not send reviewer bearer token upstream");

  const note = await fetch(`${origin}/api/review/${sessionId}/annotations`, {
    method: "POST", headers: { cookie, origin, "content-type": "application/json" },
    body: JSON.stringify({ annotation_id: "00000000-0000-4000-8000-000000000003", at_ms: 12, ended_at_ms: null, text: "Synthetic note" }),
  });
  assert.equal(note.status, 201);
  assert.equal((await note.json()).text, "Synthetic note");

  const directory = await mkdtemp(join(tmpdir(), "proctoring-projection-smoke-"));
  try {
    const python = process.env.PYTHON;
    assert.ok(python, "smoke.sh must set PYTHON to the fresh wheel environment");
    const options = {
      cwd: new URL(".", import.meta.url), encoding: "utf8",
      env: { ...process.env, PROCTORING_API_ORIGIN: `http://127.0.0.1:${apiPort}`,
        PROCTORING_PROJECTION_TOKEN: "test-only-projection-token", PROCTORING_COLLECTION_ID: collectionId,
        PROJECTION_DB: join(directory, "projection.sqlite3") },
    };
    const first = await execFileAsync(python, ["projection.py"], options);
    const resumed = await execFileAsync(python, ["projection.py"], options);
    assert.match(first.stdout, /committed cursor 5/);
    assert.match(resumed.stdout, /committed cursor 9/);
    assert.deepEqual(projectionRequests, [0, 5]);
    await execFileAsync(python, ["-c", `import sqlite3; db=sqlite3.connect(${JSON.stringify(join(directory, "projection.sqlite3"))}); assert db.execute('select cursor from projection_cursor').fetchone() == (9,); assert db.execute('select cursor from toolkit_events order by cursor').fetchall() == [(5,), (9,)]`]);
  } finally { await rm(directory, { recursive: true, force: true }); }
  console.log("host auth, backend review, annotation write, and Python cursor smoke passed");
} finally {
  await close(host);
  await close(api);
}
