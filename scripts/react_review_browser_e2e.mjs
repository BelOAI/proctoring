import fs from "node:fs/promises";
import { createServer } from "/opt/review-browser/node_modules/vite/dist/node/index.js";
import { chromium } from "/opt/review-browser/node_modules/playwright/index.mjs";

const [fixturePath, reportPath] = process.argv.slice(2);
if (!fixturePath || !reportPath) throw new Error("usage: node react_review_browser_e2e.mjs FIXTURE REPORT");
const fixture = JSON.parse(await fs.readFile(fixturePath, "utf8"));
const appRoot = "/opt/review-browser";
const server = await createServer({
  root: appRoot,
  configFile: false,
  logLevel: "error",
  server: {
    host: "127.0.0.1", port: 4173, strictPort: true,
    fs: { allow: [appRoot, "/opt/proctoring-review"] },
  },
  plugins: [{
    name: "review-e2e-fixture",
    configureServer(vite) {
      vite.middlewares.use((request, response, next) => {
        if (request.url === "/fixture") {
          response.setHeader("Content-Type", "application/json");
          response.end(JSON.stringify(fixture));
          return;
        }
        next();
      });
    },
  }],
});
await server.listen();
const browser = await chromium.launch({
  executablePath: "/usr/bin/chromium",
  headless: true,
  args: ["--no-sandbox", "--autoplay-policy=no-user-gesture-required"],
});
let annotationPayload;
try {
  const page = await browser.newPage();
  page.on("pageerror", error => { throw error; });
  await page.route("**/api/annotations", async route => {
    annotationPayload = route.request().postDataJSON();
    const upstream = await fetch(`${fixture.api_url}/v1/sessions/${fixture.session_id}/annotations`, {
      method: "POST",
      headers: { Authorization: `Bearer ${fixture.reviewer_token}`, "Content-Type": "application/json" },
      body: JSON.stringify(annotationPayload),
    });
    await route.fulfill({ status: upstream.status, contentType: "application/json", body: await upstream.text() });
  });
  await page.goto("http://127.0.0.1:4173", { waitUntil: "networkidle" });
  const video = page.locator("video[aria-label='camera:0']");
  const slider = page.getByRole("slider", { name: "Seek camera:0 timeline", exact: true });
  const seekTo = async ms => {
    await slider.press("Home");
    for (let offset = 0; offset < ms; offset += 100) await slider.press("ArrowRight");
  };

  const gapMarker = page.locator(".proctor-review__coverage.is-gap[title='gap: 00:02–00:03']");
  await gapMarker.waitFor({ state: "attached" });
  await seekTo(2_500);
  await page.getByRole("status").filter({ hasText: "Evidence gap or unavailable source at this time." }).waitFor();

  await seekTo(1_000);
  await video.waitFor({ state: "visible" });
  await video.evaluate(element => new Promise((resolve, reject) => {
    if (element.readyState >= 2) return resolve();
    element.addEventListener("canplay", resolve, { once: true });
    element.addEventListener("error", () => reject(new Error(`video failed to load: ${element.error?.message}`)), { once: true });
  }));
  const before = await video.evaluate(element => element.currentTime);
  await page.getByRole("button", { name: "Play playback" }).click();
  await page.waitForFunction(previous => {
    const element = document.querySelector("video[aria-label='camera:0']");
    return element && element.currentTime > previous + 0.05;
  }, before, { timeout: 8_000 });
  await page.getByRole("button", { name: "Pause playback" }).click();

  const cameraClips = fixture.playback_items
    .filter(clip => clip.source_id === "camera:0")
    .sort((a, b) => a.started_at_ms - b.started_at_ms);
  if (cameraClips.length !== 2) throw new Error("expected two camera playback objects");
  await seekTo(3_200);
  await video.and(page.locator(`[data-evidence-object="${cameraClips[1].object_id}"]`)).waitFor();

  await page.getByRole("button", { name: "Mark note interval" }).click();
  await seekTo(1_200);
  await slider.press("Enter");
  await seekTo(1_500);
  await slider.press("Enter");
  await page.getByText("Selected interval 00:01–00:01").waitFor();
  await page.getByPlaceholder("Describe what you observed…").fill("Browser review note interval");
  await page.getByRole("button", { name: "Save note" }).click();
  await page.getByRole("status").filter({ hasText: "Note saved." }).waitFor();
  if (!annotationPayload || Math.abs(annotationPayload.at_ms - 1_200) > 20
    || Math.abs(annotationPayload.ended_at_ms - 1_500) > 20) {
    throw new Error(`browser submitted unexpected note interval: ${JSON.stringify(annotationPayload)}`);
  }

  const listed = await fetch(`${fixture.api_url}/v1/sessions/${fixture.session_id}/annotations`, {
    headers: { Authorization: `Bearer ${fixture.reviewer_token}` },
  });
  if (!listed.ok) throw new Error(`annotation read returned HTTP ${listed.status}`);
  const pageData = await listed.json();
  const persisted = pageData.items?.find(item => item.annotation_id === annotationPayload.annotation_id);
  if (!persisted || persisted.text !== "Browser review note interval" || persisted.at_ms !== 1_200 || persisted.ended_at_ms !== 1_500) {
    throw new Error("saved browser note was not returned by the authorized annotations API");
  }
  await seekTo(2_500);
  const savedNote = page.getByRole("button", { name: /Browser review note interval/ });
  await savedNote.click();
  await page.getByText("Selected note at 00:01").waitFor();
  await page.waitForFunction(({ clipId, clipTime }) => {
    const element = document.querySelector("video[aria-label='camera:0']");
    return element?.dataset.evidenceObject === clipId &&
      Math.abs(element.currentTime - clipTime) < 0.12;
  }, { clipId: cameraClips[0].object_id, clipTime: (persisted.at_ms - cameraClips[0].started_at_ms) / 1000 },
  { timeout: 8_000 });
  await fs.writeFile(reportPath, JSON.stringify({
    schema_version: 1,
    result: "pass",
    browser: "Chromium",
    verified: ["real signed media playback", "durable coverage gap", "interval note saved and read back through API"],
    annotation: { annotation_id: persisted.annotation_id, at_ms: persisted.at_ms, ended_at_ms: persisted.ended_at_ms },
  }, null, 2) + "\n");
} finally {
  await browser.close();
  await server.close();
}
