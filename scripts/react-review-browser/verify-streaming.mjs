import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL(".", import.meta.url));
const repo = fileURLToPath(new URL("../..", import.meta.url));
const review = join(repo, "sdks/react-review");

async function samples(directory) {
  const video = join(directory, "video.mp4");
  const audio = join(directory, "audio.mp4");
  const historical = join(directory, "historical.mp4");
  const base = ["-v", "error", "-f", "lavfi", "-t", "5", "-i"];
  const fragmented = ["-movflags", "+frag_keyframe+empty_moov+default_base_moof"];
  execFileSync("ffmpeg", [...base, "testsrc2=size=640x360:rate=25", "-pix_fmt", "yuv420p", "-c:v", "libx264", "-crf", "18",
    "-g", "25", "-keyint_min", "25", "-sc_threshold", "0", ...fragmented, video]);
  execFileSync("ffmpeg", [...base, "sine=frequency=440:sample_rate=48000", "-c:a", "aac",
    "-frag_duration", "1000000", ...fragmented, audio]);
  execFileSync("ffmpeg", ["-v", "error", "-i", video, "-c", "copy", "-movflags", "+faststart", historical]);
  return { video: await readFile(video), audio: await readFile(audio), historical: await readFile(historical) };
}

export async function verifyStreamingReview({ createServer, chromium, webkit, devices, serve }) {
  const directory = await mkdtemp(join(tmpdir(), "proctoring-review-"));
  const media = await samples(directory);
  let requests = [];
  let notes = [];
  let contestLoads = 0;
  let complete;
  let release;
  let held;
  let scenario = "";
  let waiting;
  let resume;
  const profiles = process.env.REVIEW_BROWSER_PROFILES?.split(",") ?? ["chromium", "webkit", "iphone"];
  const server = await createServer({
    root: review, configFile: false, logLevel: "error",
    resolve: { dedupe: ["react", "react-dom", "@gravity-ui/uikit"] },
    optimizeDeps: { include: ["react", "react-dom/client", "react/jsx-runtime", "@gravity-ui/uikit"] },
    server: { host: "127.0.0.1", fs: { allow: [repo] } },
    plugins: [{
      name: "streaming-fixture",
      configureServer(vite) {
        vite.middlewares.use(async (request, response, next) => {
          const url = new URL(request.url, "http://localhost");
          const json = payload => {
            response.setHeader("Content-Type", "application/json");
            response.end(JSON.stringify(payload));
          };
          if (url.pathname === "/") {
            response.setHeader("Content-Type", "text/html");
            response.end((await readFile(join(root, "index.html"), "utf8"))
              .replace("/main.jsx", `/@fs${join(root, "streaming.jsx")}`)
              .replace("<body>", serve ? `<body><script>
                addEventListener("error", event => fetch("/browser-error", { method: "POST", body: String(event.message || event.target?.src) }));
                addEventListener("unhandledrejection", event => fetch("/browser-error", { method: "POST", body: String(event.reason) }));
              </script>` : "<body>"));
          } else if (serve && url.pathname === "/browser-error") {
            for await (const bytes of request) console.error(bytes.toString());
            response.end();
          } else if (serve && url.pathname === "/results") {
            json({ complete, notes: notes.length, transfers: requests.map(({ file, status, method, headers }) => ({
              file, status, method, range: Boolean(headers.range), authenticated: Boolean(headers.authorization || headers.cookie),
            })) });
          } else if (url.pathname === "/contest-data") {
            contestLoads++;
            json({ entries: [
              { id: "start", at: 700, title: "Contest start", kind: "anchor" },
              { id: "submission", at: 5400, title: "Problem A submission", detail: "Accepted · 100 points" },
            ], series: [{ id: "points", label: "Score", points: [{ at: 5400, value: 100, title: "Score 100" }] }] });
          } else if (url.pathname === "/recordings") {
            if (scenario === "denied") {
              response.statusCode = 403;
              return response.end();
            }
            const item = (id, source, start, end, file) => ({
              object_id: id, source_id: source, started_at_ms: start, ended_at_ms: end, media_validation_status: "valid",
              content_type: source.startsWith("mic") ? "audio/mp4" : "video/mp4",
              expires_at: Math.floor(Date.now() / 1000) + 300,
              url: `http://${request.headers.host}/media/${file}`,
            });
            const renewed = url.searchParams.has("renewed");
            const objects = scenario ? [
              item("early", "screen:0", 0, 5000, "early"),
              item("slow", "camera:0", 5000, 10000, "slow"),
              item("fast", "screen:0", 5000, 10000, "fast"),
              item("sound", "mic:0", 5000, 10000, "audio"),
              item("tail", "screen:0", 10000, 12000, "tail"),
            ] : [
                item("camera-start", "camera:0", 0, 5000, "video"),
                item("camera-next", "camera:0", 5000, 10000, "next"),
                item("camera-later", "camera:0", 11000, 16000, "historical"),
                item("screen", "screen:0", 0, 5000, renewed ? "screen" : "expired"),
                item("microphone", "mic:0", 0, 5000, "audio"),
              ];
            // This fixture stands in for the API, including its per-run HLS manifests.
            const playlists = (scenario ? objects.map(item => [item]) : [[objects[0], objects[1]], [objects[2]], [objects[3]], [objects[4]]]).map(run => ({
              source_id: run[0].source_id, start_ms: run[0].started_at_ms, end_ms: run.at(-1).ended_at_ms,
              object_ids: run.map(object => object.object_id),
              manifest: ["#EXTM3U", "#EXT-X-VERSION:7", "#EXT-X-PLAYLIST-TYPE:VOD", "#EXT-X-TARGETDURATION:5",
                ...run.flatMap(({url}, index) => [...(index ? ["#EXT-X-DISCONTINUITY"] : []),
                  `#EXT-X-MAP:URI="${url}"`, "#EXTINF:5.000,", url]),
                "#EXT-X-ENDLIST", ""].join("\n"),
            }));
            json({ objects, playlists,
              coverage: [{ source_id: "camera:0", started_at_ms: 10000, ended_at_ms: 11000, state: "gap" }],
              annotations: notes, transcripts: [], findings: [], technical_events: [],
            });
          } else if (url.pathname === "/notes") {
            let body = "";
            for await (const bytes of request) body += bytes.toString();
            notes.push(JSON.parse(body));
            json(notes.at(-1));
          } else if (url.pathname.startsWith("/media/")) {
            const file = url.pathname.split("/").at(-1);
            if (file === "slow" && scenario === "delay") await waiting;
            const status = file === "expired" ? 403 : file === "slow" && scenario === "failure" ? 503 : 200;
            requests.push({ file, status, method: request.method, headers: request.headers });
            response.statusCode = status;
            if (status !== 200) return response.end();
            const bytes = media[file] ?? media.video;
            response.setHeader("Content-Type", file === "audio" ? "audio/mp4" : "video/mp4");
            response.setHeader("Content-Length", bytes.length);
            if (file === "video") {
              let split = bytes.indexOf("moof");
              for (let count = 0; count < 3; count++) split = bytes.indexOf("moof", split + 4);
              assert(split > 0);
              response.write(bytes.subarray(0, split + 4));
              if (serve) {
                await new Promise(resolve => setTimeout(resolve, 12_000));
              } else {
                await Promise.race([held, new Promise(resolve => response.once("close", resolve))]);
              }
              if (!response.destroyed) {
                complete = true;
                response.end(bytes.subarray(split + 4));
              }
            } else response.end(bytes);
          } else next();
        });
      },
    }],
  });
  try {
    await server.listen();
    const origin = server.resolvedUrls.local[0];
    if (serve) {
      console.log(origin);
      await new Promise(resolve => process.once("SIGINT", resolve));
      return;
    }
    for (const profile of profiles) {
      requests = [];
      notes = [];
      contestLoads = 0;
      complete = false;
      held = new Promise(resolve => { release = resolve; });
      const browser = await (profile === "chromium" ? chromium : webkit).launch({
        executablePath: profile === "chromium" ? process.env.REVIEW_CHROMIUM_PATH : undefined,
        args: profile === "chromium" ? ["--autoplay-policy=no-user-gesture-required"] : [],
      });
      try {
        const page = await browser.newPage(profile === "iphone" ? devices["iPhone 15"] : { viewport: { width: 1440, height: 900 } });
        page.setDefaultTimeout(10_000);
        page.on("pageerror", error => console.error(error));
        await page.context().addCookies([{ url: origin, name: "browser_fixture_session", value: "synthetic" }]);
        const theme = profile === "webkit" ? "dark" : "light";
        await page.addInitScript(() => {
          window.framesSeen = {};
          window.starts = {};
          addEventListener("click", () => { window.clicked ??= performance.now(); }, true);
          addEventListener("playing", ({ target }) => {
            if (target instanceof HTMLMediaElement) window.starts[target.getAttribute("aria-label")] ??= performance.now();
          }, true);
          new MutationObserver(() => {
            for (const video of document.querySelectorAll("video")) {
              if (video.watching || !video.requestVideoFrameCallback) continue;
              video.watching = true;
              const observe = (now, frame) => {
                const id = video.getAttribute("aria-label");
                if (frame.mediaTime >= 0.18 && getComputedStyle(video).visibility !== "hidden") {
                  if (video.isConnected) window.framesSeen[id] = { now, time: frame.mediaTime };
                } else if (video.isConnected) video.requestVideoFrameCallback(observe);
              };
              video.requestVideoFrameCallback(observe);
            }
          }).observe(document, { childList: true, subtree: true });
        });
        await page.goto(`${origin}?theme=${theme}`);
        const video = page.getByLabel("camera:0", { exact: true });
        await video.waitFor({ timeout: 12_000 });
        const primarySize = await video.boundingBox();
        const previewSize = await page.getByLabel("screen:0", { exact: true }).boundingBox();
        const mobile = profile === "iphone";
        assert(primarySize.width >= page.viewportSize().width * (mobile ? 0.9 : 0.65));
        assert(primarySize.height >= page.viewportSize().height * (mobile ? 0.38 : 0.55));
        assert(previewSize.width >= (mobile ? 160 : 175));
        await page.waitForFunction(dark => {
          const color = getComputedStyle(document.body).backgroundColor;
          const channels = color.match(/[\d.]+/g)?.map(Number);
          if (!channels || channels.length < 3 || channels[3] === 0) return false;
          return channels.slice(0, 3).every(channel => channel < 127) === dark;
        }, theme === "dark");
        await page.getByRole("button", { name: "Network recovered", exact: true }).waitFor();
        assert.equal(contestLoads, 0);
        const seek = page.getByRole("slider", { name: "Recording timeline" });
        await page.getByRole("button", { name: "Play", exact: true }).click();
        await page.waitForFunction(() => {
          const camera = document.querySelector('video[aria-label="camera:0"]');
          const screen = document.querySelector('video[aria-label="screen:0"]');
          const audio = document.querySelector("audio");
          return camera?.currentTime > 0.5 && screen?.currentTime > 0.5 && audio?.currentTime > 0.5
            && Math.abs(camera.currentTime - audio.currentTime) < 0.35;
        }, undefined, { timeout: 12_000 }).catch(async error => {
          console.error(await page.locator("video, audio").evaluateAll(media => media.map(element => ({
            label: element.getAttribute("aria-label"), time: element.currentTime, paused: element.paused,
            ready: element.readyState, error: element.error?.code,
          }))));
          console.error(requests.map(({ file, status }) => ({ file, status })));
          throw error;
        });
        console.log("playback-sample", profile, JSON.stringify(await page.evaluate(() => ({
          frames: window.framesSeen, starts: window.starts, clicked: window.clicked,
          times: [...document.querySelectorAll("audio, video")].map(node => node.currentTime),
        }))));
        assert(!complete, "playback started after the complete transfer");
        assert.equal(requests.filter(entry => entry.file === "video").length, 1, "init and media must use one GET");
        assert.equal(requests.filter(entry => entry.file === "expired").length, 1);
        assert.equal(requests.filter(entry => entry.file === "screen").length, 1);
        if (process.env.REVIEW_BROWSER_SCREENSHOTS) await page.screenshot({
          path: join(process.env.REVIEW_BROWSER_SCREENSHOTS, `review-${profile}-${theme}.png`),
        });
        release();
        await page.getByRole("button", { name: "Pause", exact: true }).click();
        await seek.press("End");
        await seek.press("ArrowLeft");
        await page.waitForFunction(() => document.querySelector('video[aria-label="camera:0"]')?.readyState >= 2, undefined, { timeout: 12_000 });
        assert(requests.some(entry => entry.file === "historical"), "historical MP4 did not load");
        if (mobile) await page.getByRole("button", { name: "Review panel", exact: true }).click();
        await page.getByRole("button", { name: "Add note", exact: true }).click();
        await page.getByRole("textbox", { name: "Review note" }).fill("Synthetic review note");
        await page.getByRole("button", { name: "Save", exact: true }).click();
        await page.getByRole("button", { name: "Synthetic review note", exact: true }).waitFor();
        assert.equal(notes.length, 1);
        assert.match(notes[0].annotation_id, /^[a-f0-9-]{36}$/);
        await page.getByRole("tab", { name: "Contest", exact: true }).click();
        await page.getByRole("button", { name: /\d:\d\d Problem A submission/ }).waitFor();
        await page.getByRole("button", { name: "Score 100", exact: true }).waitFor();
        assert.equal(contestLoads, 1);
        await page.getByRole("tab", { name: "Device telemetry", exact: true }).click();
        await page.getByRole("button", { name: /Network recovered Connection restored/ }).click();
        await page.waitForFunction(() => document.body.dataset.position === "2200");
        const player = page.getByRole("region", { name: "Recording review", exact: true });
        await player.press("ArrowRight");
        await page.waitForFunction(() => document.body.dataset.position === "7200");
        await player.press("ArrowLeft");
        await page.waitForFunction(() => document.body.dataset.position === "2200");
        await player.press("Home");
        await page.waitForFunction(() => document.body.dataset.position === "0");
        await player.press("End");
        await page.waitForFunction(() => document.body.dataset.position === "16000");
        await player.press("m");
        assert.equal(await page.getByRole("button", { name: "Toggle audio" }).getAttribute("aria-pressed"), "true");
        await player.press("Space");
        await page.getByRole("button", { name: "Pause", exact: true }).waitFor();
        await player.press("Space");
        await page.getByRole("button", { name: "Play", exact: true }).waitFor();
        for (const request of requests) {
          assert.equal(request.method, "GET");
          assert.notEqual(request.status, 206);
          for (const header of ["range", "authorization", "cookie"]) assert.equal(request.headers[header], undefined);
        }
        console.log(`${profile} ${theme}: progressive playback, synchronized tracks, expired URL retry, historical MP4, keyboard seek, annotation and data sources passed`);

        // Let the previous component release incomplete HLS requests before navigation.
        await player.press("End");
        await page.locator("video, audio").first().waitFor({state: "detached"});
        scenario = "delay";
        waiting = new Promise(resolve => { resume = resolve; });
        requests = [];
        await page.goto(`${origin}?delay`);
        const screen = page.getByLabel("screen:0", { exact: true });
        await screen.waitFor();
        await page.evaluate(() => { window.framesSeen = {}; window.starts = {}; window.clicked = undefined; });
        await player.press("ArrowRight");
        await page.waitForFunction(() => document.body.dataset.position === "7200");
        await page.getByRole("button", { name: "Play", exact: true }).click();
        await page.waitForFunction(() => {
          const screen = document.querySelector('video[aria-label="screen:0"]');
          return screen && screen.readyState >= 2 && !screen.seeking && screen.currentTime >= 2.1
            && getComputedStyle(screen).opacity === "1" && window.framesSeen["screen:0"]?.time >= 2.1;
        });
        await page.waitForTimeout(300);
        assert.equal(await page.evaluate(() => document.body.dataset.position), "7200");
        assert(await page.locator("audio, video").evaluateAll(nodes => nodes.every(node => node.paused && node.muted)));
        resume();
        await page.waitForFunction(() => Number(document.body.dataset.position) > 7500);
        const times = await page.locator("video, audio").evaluateAll(nodes => nodes.map(node => node.currentTime));
        assert.equal(times.length, 3);
        assert(Math.max(...times) - Math.min(...times) < 0.25, JSON.stringify(times));
        await page.getByRole("button", { name: "Pause", exact: true }).click();
        console.log("seek-sample", profile, JSON.stringify(await page.evaluate(() => ({
          frames: window.framesSeen, starts: window.starts, clicked: window.clicked,
        }))), JSON.stringify(times));

        scenario = "failure";
        requests = [];
        await player.press("Home");
        await page.waitForFunction(() => document.body.dataset.position === "0");
        // Back to the two-video interval with an unavailable camera.
        await player.press("ArrowRight");
        await page.getByRole("button", { name: "Play", exact: true }).click();
        const retry = page.getByRole("button", { name: "Retry", exact: true });
        await retry.waitFor();
        assert.equal(requests.filter(row => row.file === "slow").length, 2);
        assert.equal(await page.evaluate(() => document.body.dataset.position), "5000");
        const otherReads = requests.filter(row => ["fast","audio"].includes(row.file)).length;
        await retry.press("Enter");
        await page.waitForFunction(() => !document.querySelector('[role="alert"]'));
        await retry.waitFor();
        assert.equal(requests.filter(row => row.file === "slow").length, 4);
        assert.equal(requests.filter(row => ["fast","audio"].includes(row.file)).length, otherReads);
        const exclude = page.getByRole("button", { name: "Continue without this track" });
        const earlyReads = requests.filter(row => row.file === "early").length;
        // The first rAF timestamp can predate the effect that resumed playback.
        // Hold the frame clock briefly across React's commit and effect so
        // the boundary check also runs when the effect is deferred.
        await exclude.evaluate(button => {
          button.addEventListener("click", () => {
            const original = window.requestAnimationFrame;
            const first = performance.now() - 16;
            window.requestAnimationFrame = callback => original.call(window, () => callback(first));
            setTimeout(() => { window.requestAnimationFrame = original; }, 120);
            window.resumePositions = [];
            const observer = new MutationObserver(() => {
              const position = Number(document.body.dataset.position);
              window.resumePositions.push(position);
              if (position > 5250) observer.disconnect();
            });
            observer.observe(document.body, { attributes: true, attributeFilter: ["data-position"] });
          }, { once: true, capture: true });
        });
        await exclude.press("Enter");
        await page.getByText("Excluded · camera:0").waitFor();
        await page.waitForFunction(() => window.resumePositions.some(t => t < 5000 || t > 5250));
        const resumed = await page.evaluate(() => window.resumePositions);
        assert(resumed.every(t => t >= 5000), `Playback rewound after exclusion: ${JSON.stringify(resumed)}`);
        assert.equal(requests.filter(row => row.file === "early").length, earlyReads);
        scenario = "restored";
        await page.getByRole("button", { name: "Show", exact: true }).click();
        await page.waitForFunction(() => document.querySelector('video[aria-label="camera:0"]')?.paused === false);
        // The known camera gap must not hold the remaining screen.
        await player.press("ArrowRight");
        await page.waitForFunction(() => Number(document.body.dataset.position) > 10500);
        assert.equal(await retry.count(), 0);
        scenario = "denied";
        await page.getByRole("button", { name: "Refresh", exact: true }).click();
        await page.getByText("Recording access has ended").waitFor();
        assert.equal(await page.locator("audio, video").count(), 0);
        assert.equal(await retry.count(), 0);
        console.log(profile, "held frame, synchronized seek, bounded retry, explicit exclusion, gap and revocation passed");
      } finally {
        scenario = "";
        resume?.();
        release();
        await browser.close();
      }
    }
  } finally {
    await server.close();
    await rm(directory, { recursive: true, force: true });
  }
}
