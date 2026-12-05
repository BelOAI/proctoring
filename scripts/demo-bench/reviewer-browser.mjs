import assert from "node:assert/strict";
import { createHash, randomBytes, randomUUID } from "node:crypto";
import { createServer } from "../../desktop/node_modules/vite/dist/node/index.js";
import { writeFile } from "node:fs/promises";
import { chromium } from "../../desktop/node_modules/playwright/index.mjs";
import { resolve } from "node:path";

const [sessionId, collectionId, otherSessionId, reportDir] = process.argv.slice(2);
const password = process.env.PROCTORING_DEMO_PASSWORD;
const stateDirectory = process.env.PROCTORING_DEMO_STATE;
if (![sessionId, collectionId, otherSessionId, reportDir, password, stateDirectory].every(Boolean)) {
  throw new Error("usage: reviewer-browser.mjs SESSION COLLECTION OTHER_SESSION REPORT_DIR (demo state and password from environment)");
}
const origin = "http://127.0.0.1:18080";
const reviewerClient = "proctoring-bench-reviewer";
const redirectUri = "proctoring://oauth/callback";
const api = `${origin}/v1`;
const fetchJson = async (url, token) => {
  const response = await fetch(url, { headers: token ? { Authorization: `Bearer ${token}` } : {} });
  if (!response.ok) throw new Error(`${url} returned HTTP ${response.status}: ${await response.text()}`);
  return response.json();
};

async function authorizeReviewer(browser, session, collection, secret) {
  const contextResponse = await fetch("http://127.0.0.1:18082/review-context", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ password: secret, session_id: session, collection_id: collection }),
  });
  assert.equal(contextResponse.status, 200, "demo password must guard reviewer grant setup");
  const verifier = randomBytes(32).toString("base64url");
  const challenge = createHash("sha256").update(verifier).digest("base64url");
  const state = randomBytes(24).toString("base64url");
  const auth = new URL("http://127.0.0.1:14444/oauth2/auth");
  for (const [key, value] of Object.entries({
    client_id: reviewerClient, redirect_uri: redirectUri, response_type: "code",
    scope: "openid", audience: "proctoring-bench", state,
    code_challenge: challenge, code_challenge_method: "S256",
  })) auth.searchParams.set(key, value);
  const page = await browser.newPage({ viewport: { width: 1440, height: 1000 } });
  const navigation = await page.goto(auth.toString(), { waitUntil: "domcontentloaded" });
  assert.ok(navigation?.ok(), "reviewer authorization page should load");
  await page.getByLabel("Demo password").fill(secret);
  await page.getByRole("button", { name: "Sign in", exact: true }).click();
  const consent = page.getByRole("button", { name: "Allow session", exact: true });
  await consent.waitFor();
  const [response] = await Promise.all([
    page.waitForResponse(async item => (await item.headerValue("location"))?.startsWith(`${redirectUri}?`)),
    consent.click({ noWaitAfter: true }),
  ]);
  const callback = new URL(await response.headerValue("location"));
  assert.equal(callback.searchParams.get("state"), state, "reviewer OAuth state should match");
  const code = callback.searchParams.get("code");
  assert.ok(code, "Hydra should return an authorization code");
  const tokenResponse = await fetch("http://127.0.0.1:14444/oauth2/token", {
    method: "POST", headers: { "Content-Type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams({
      grant_type: "authorization_code", client_id: reviewerClient, code,
      redirect_uri: redirectUri, code_verifier: verifier,
    }),
  });
  if (!tokenResponse.ok) throw new Error(`reviewer PKCE exchange failed with HTTP ${tokenResponse.status}`);
  const token = (await tokenResponse.json()).access_token;
  await page.close();
  return token;
}

const browser = await chromium.launch({ channel: "chrome", headless: true });
try {
  const reviewerToken = await authorizeReviewer(browser, sessionId, collectionId, password);
  assert.ok(reviewerToken, "reviewer token should be issued");

  const playback = await fetchJson(`${api}/sessions/${sessionId}/playback`, reviewerToken);
  const coverage = await fetchJson(`${api}/sessions/${sessionId}/coverage`, reviewerToken);
  const annotations = await fetchJson(`${api}/sessions/${sessionId}/annotations`, reviewerToken);
  assert.ok(playback.items?.length > 0 && playback.items.every(item => item.media_validation_status === "valid" && item.url),
    "reviewer-scoped playback should contain validated signed media URLs");
  assert.ok(coverage.items?.length > 0, "reviewer-scoped coverage should be available");
  const outOfScope = await fetch(`${api}/sessions/${otherSessionId}/playback`, {
    headers: { Authorization: `Bearer ${reviewerToken}` },
  });
  assert.equal(outOfScope.status, 403, "reviewer grant must reject a different session");
  const duration = Math.max(...coverage.items.map(item => item.ended_at_ms));
  const fixture = { duration_ms: duration, playback_items: playback.items, coverage: coverage.items, annotations: annotations.items ?? [] };

  const reviewRoot = resolve("../scripts/demo-bench");
  const server = await createServer({
    root: reviewRoot, cacheDir: resolve(stateDirectory, "review-vite"),
    configFile: false, logLevel: "error",
    resolve: { alias: [
      { find: /^react-dom\/client$/, replacement: resolve("node_modules/react-dom/client.js") },
      { find: /^react\/(.*)$/, replacement: `${resolve("node_modules/react")}/$1` },
      { find: /^react$/, replacement: resolve("node_modules/react/index.js") },
    ] },
    server: { host: "127.0.0.1", port: 4174, strictPort: true, fs: { allow: [resolve("..")] } },
    plugins: [{ name: "bench-real-review", configureServer(vite) {
      vite.middlewares.use(async (request, response, next) => {
        if (request.url === "/fixture") {
          response.setHeader("Content-Type", "application/json");
          response.end(JSON.stringify(fixture));
        } else if (request.url === "/api/annotations" && request.method === "POST") {
          let body = "";
          for await (const chunk of request) body += chunk;
          const saved = await fetch(`${api}/sessions/${sessionId}/annotations`, {
            method: "POST", headers: { Authorization: `Bearer ${reviewerToken}`, "Content-Type": "application/json" },
            body,
          });
          response.statusCode = saved.status;
          response.setHeader("Content-Type", "application/json");
          response.end(await saved.text());
        } else next();
      });
    } }],
  });
  await server.listen();
  try {
    const reviewPage = await browser.newPage({ viewport: { width: 1440, height: 1000 } });
    reviewPage.on("pageerror", error => { throw error; });
    await reviewPage.goto("http://127.0.0.1:4174/reviewer.html", { waitUntil: "networkidle" });
    const videoObject = playback.items.find(item => item.content_type?.startsWith("video/"));
    assert.ok(videoObject, "synthetic review should include a video object");
    const video = reviewPage.locator(`video[aria-label="${videoObject.source_id}"]`);
    const slider = reviewPage.getByRole("slider", { name: `Seek ${videoObject.source_id} timeline`, exact: true });
    await slider.waitFor();
    await slider.press("Home");
    const videoOffset = Math.max(0, videoObject.started_at_ms) + 300;
    for (let i = 0; i < Math.min(20, Math.floor(videoOffset / 100)); i++) await slider.press("ArrowRight");
    await video.waitFor({ state: "visible" });
    await video.evaluate(element => new Promise((resolve, reject) => {
      if (element.readyState >= 2) return resolve();
      element.addEventListener("canplay", resolve, { once: true });
      element.addEventListener("error", () => reject(new Error("signed synthetic media could not be decoded")), { once: true });
    }));
    const before = await video.evaluate(element => element.currentTime);
    await reviewPage.getByRole("button", { name: "Play playback" }).click();
    await reviewPage.waitForFunction(({ sourceId, before }) => {
      const element = document.querySelector(`video[aria-label="${sourceId}"]`);
      return element && element.currentTime > before + 0.05;
    }, { sourceId: videoObject.source_id, before }, { timeout: 8_000 });
    await reviewPage.getByRole("button", { name: "Pause playback" }).click();
    await reviewPage.getByRole("button", { name: "Mark note interval" }).click();
    await slider.press("Home");
    for (let i = 0; i < Math.min(8, Math.floor(duration / 100)); i++) await slider.press("ArrowRight");
    await slider.press("Enter");
    for (let i = 0; i < Math.min(5, Math.floor(duration / 100)); i++) await slider.press("ArrowRight");
    await slider.press("Enter");
    await reviewPage.getByPlaceholder("Describe what you observed…").fill("Synthetic reviewer note");
    await reviewPage.getByRole("button", { name: "Save note" }).click();
    await reviewPage.getByRole("status").filter({ hasText: "Note saved." }).waitFor();
    const savedAnnotations = await fetchJson(`${api}/sessions/${sessionId}/annotations`, reviewerToken);
    assert.ok(savedAnnotations.items?.some(item => item.text === "Synthetic reviewer note"),
      "human annotation should round-trip through the API");
    await reviewPage.locator(".proctor-review").screenshot({
      path: resolve(reportDir, "review-annotation.png"), animations: "disabled",
    });
  } finally {
    await server.close();
  }
  const otherCollectionToken = await authorizeReviewer(browser, sessionId, randomUUID(), password);
  const wrongCollection = await fetch(`${api}/sessions/${sessionId}/playback`, {
    headers: { Authorization: `Bearer ${otherCollectionToken}` },
  });
  assert.equal(wrongCollection.status, 403, "reviewer grant must reject a different collection");
  const result = { result: "pass", session_id: sessionId, collection_id: collectionId,
    objects: playback.items.length, note: "Synthetic reviewer note",
    out_of_scope_session_status: outOfScope.status, wrong_collection_status: wrongCollection.status };
  await writeFile(resolve(reportDir, "review-verification.json"), `${JSON.stringify(result, null, 2)}\n`);
  console.log(JSON.stringify(result));
} finally {
  await browser.close();
}
