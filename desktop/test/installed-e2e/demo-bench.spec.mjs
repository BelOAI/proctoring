import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { once } from "node:events";
import { readFile, unlink, writeFile } from "node:fs/promises";
import path from "node:path";
import { chromium } from "playwright";

const state = process.env.PROCTORING_DEMO_STATE;
const report = process.env.PROCTORING_DEMO_REPORT;
const locale = process.env.PROCTORING_DEMO_LOCALE ?? "en";
const russian = {
  "Continue in browser": "Продолжить в браузере",
  "Start recording": "Начать запись",
  "Stop recording": "Остановить запись",
  "Keep recording": "Продолжить запись",
  "Finish your session": "Завершение сессии",
  "Submit session": "Отправить сессию",
  "Session submitted": "Сессия отправлена",
  "Recording": "Идёт запись",
  "Open another session": "Открыть другую сессию"
};
const cluster = process.env.PROCTORING_DEMO_CONTEXT;
const fixtureSources = ["camera:demo", "display:demo", "microphone:demo"];

function inspect(command, ...args) {
  return JSON.parse(execFileSync("python3", [
    "../scripts/demo-bench/bench.py", "--context", cluster, command, ...args,
  ], { encoding: "utf8", timeout: 90_000 }));
}

const server = session => inspect("inspect", session);
const journal = session => inspect("journal", state, session);
const text = label => locale === "ru" ? russian[label] : label;
const button = label => $(`button=${text(label)}`);
const heading = label => $(`.view-title=${text(label)}`);
const screenshot = name => browser.saveScreenshot(path.join(report, `${name}.png`));

async function ready(element, error, timeout = 60_000) {
  await browser.waitUntil(async () => await element.isExisting() && await element.isEnabled()
    && await element.isDisplayed(), { timeout, interval: 350, timeoutMsg: error });
}

async function pointStorageAtCluster() {
  const child = spawn("kubectl", [
    "--context", cluster, "-n", "proctoring-bench", "port-forward", "--address", "127.0.0.1",
    "service/storage", "19090:9090",
  ], { stdio: ["ignore", "pipe", "pipe"] });
  try {
    await new Promise((resolve, reject) => {
      const rejectIfExited = () => reject(new Error("The demo storage forward exited before binding."));
      const timer = setTimeout(() => reject(new Error("The demo storage did not bind.")), 20_000);
      child.once("error", reject);
      child.once("exit", rejectIfExited);
      child.stdout.on("data", chunk => {
        if (!chunk.toString().includes("Forwarding from 127.0.0.1:19090")) return;
        clearTimeout(timer);
        child.off("exit", rejectIfExited);
        resolve();
      });
      child.stderr.resume();
    });
    return child;
  } catch (error) {
    child.kill();
    throw error;
  }
}

async function finishStorageForward(child) {
  if (child && child.exitCode === null && child.signalCode === null) {
    const exited = once(child, "exit");
    child.kill();
    await exited;
  }
}

async function login(lane) {
  const continueButton = button("Continue in browser");
  await ready(continueButton, "The installed app did not show the browser sign-in action.");
  await screenshot(`${lane}-sign-in`);
  const handoff = path.join(state, "browser-url");
  await continueButton.click();
  let authorizationUrl;
  await browser.waitUntil(async () => {
    try {
      authorizationUrl = await readFile(handoff, "utf8");
      return true;
    } catch (error) {
      if (error.code === "ENOENT") return false;
      throw error;
    }
  }, { timeout: 30_000, timeoutMsg: "The desktop did not hand off authorization to the browser." });
  await unlink(handoff);
  const authorization = new URL(authorizationUrl);
  assert.equal(authorization.origin, "http://127.0.0.1:14444");
  assert.equal(authorization.searchParams.get("code_challenge_method"), "S256");
  assert.ok(authorization.searchParams.get("code_challenge"), "The desktop must supply a PKCE challenge.");
  assert.equal(authorization.searchParams.get("redirect_uri"), "proctoring://oauth/callback");

  const chrome = await chromium.launch(process.env.CI === "true" ? {} : { channel: "chrome" });
  let callback;
  let browserStep = "open Hydra authorization";
  const page = await chrome.newPage();
  try {
    await page.goto(authorizationUrl, { waitUntil: "domcontentloaded" });
    browserStep = "complete the demo login";
    await page.getByLabel("Demo password").fill(process.env.PROCTORING_DEMO_PASSWORD);
    await page.getByRole("button", { name: "Sign in", exact: true }).click();
    browserStep = "confirm consent and receive the callback";
    const consentButton = page.getByRole("button", { name: "Allow session", exact: true });
    await consentButton.waitFor();
    const [response] = await Promise.all([
      page.waitForResponse(async item =>
        (await item.headerValue("location"))?.startsWith("proctoring://oauth/callback?")),
      consentButton.click({ noWaitAfter: true }),
    ]);
    callback = await response.headerValue("location");
  } catch (error) {
    await page.screenshot({ path: path.join(report, `${lane}-browser-failed.png`) }).catch(() => {});
    throw new Error(`Hydra sign-in failed at the step to ${browserStep} (${error.name}).`);
  } finally {
    await chrome.close();
  }
  const result = new URL(callback);
  assert.ok(result.searchParams.has("code"), "Hydra did not return an authorization code.");
  assert.ok(result.searchParams.get("state") === authorization.searchParams.get("state"),
    "Hydra returned a callback belonging to another request.");
  try {
    if (process.platform === "darwin") {
      const bundle = path.resolve(process.env.PROCTORING_WDIO_APPLICATION, "..", "..", "..");
      execFileSync("open", ["-a", bundle, callback], { stdio: "ignore", timeout: 15_000 });
    } else {
      // The installed package's second process forwards the native deep link
      // to the running single instance in the same desktop session.
      execFileSync(process.env.PROCTORING_WDIO_APPLICATION, [callback], { stdio: "ignore", timeout: 15_000 });
    }
  } catch {
    throw new Error("The desktop OS could not deliver the Hydra callback.");
  }
  try {
    await ready(button("Start recording"), "The desktop did not admit the Hydra session.");
  } catch (error) {
    const visible = await $("main").getText();
    throw new Error(`${error.message}\n${visible}`);
  }
  const session = await $(".session-reference span[title]").getAttribute("title");
  const first = server(session);
  assert.equal(first.session?.id, session);
  assert.equal(first.session?.status, "admitted");
  assert.ok(first.session?.hostReference, "Admission must preserve the Hydra entitlement reference.");
  const ui = await $("body").getText();
  for (const source of ["Demo display", "Demo camera", "Demo microphone"]) assert.ok(ui.includes(source));
  await screenshot(`${lane}-setup`);
  return first;
}

async function confirmStop() {
  await button("Stop recording").click();
  const dialog = await $("dialog[open]");
  await dialog.waitForDisplayed();
  assert.equal(await browser.execute(() => document.activeElement?.textContent?.trim()), text("Keep recording"));
  const started = new Date().toISOString();
  await dialog.$(`button=${text("Stop recording")}`).click();
  await heading("Finish your session").waitForDisplayed({ timeout: 30_000 });
  return { requestedAt: started, idleAt: new Date().toISOString() };
}

async function queueSubmission() {
  await ready(button("Submit session"), "Submission did not become available after Stop.");
  await button("Submit session").click();
  await $("dialog[open]").$(`button=${text("Submit session")}`).click();
}

async function reconcile(session) {
  let observed;
  await browser.waitUntil(() => {
    observed = server(session);
    return observed.manifest && observed.objects.every(object => object.mediaStatus === "valid");
  }, { timeout: 120_000, interval: 1500, timeoutMsg: "The server did not finalize and validate the evidence." });
  await heading("Session submitted").waitForDisplayed({ timeout: 30_000 });
  const local = journal(session);
  assert.equal(observed.session.status, "completed");
  assert.equal(local.manifest.manifest_id, observed.manifest.manifest_id);
  assert.equal(local.manifest.sha256, observed.manifest.sha256);
  const ids = observed.objects.map(item => item.id).sort();
  assert.ok(ids.length >= fixtureSources.length);
  assert.deepEqual([...observed.manifest.object_ids].sort(), ids);
  assert.deepEqual(JSON.parse(local.manifest.object_ids_json).sort(), ids);
  assert.deepEqual(local.objects.map(item => item.id).sort(), ids);
  for (const item of local.objects) {
    const remote = observed.objects.find(object => object.id === item.id);
    assert.equal(item.state, "confirmed");
    assert.equal(item.source, remote.source);
    assert.equal(item.size, remote.size);
    assert.equal(item.sha256, remote.sha256);
    assert.equal(item.fileSize, remote.size);
    assert.equal(item.fileSha256, remote.sha256);
  }
  return { local, server: observed };
}

const suite = state ? describe : describe.skip;
suite("installed desktop with Hydra and the Kind demo API", function () {
  it("submits after an offline recording and during a connected recording", async function () {
    this.timeout(480_000);
    let storage;
    try {
      await browser.waitUntil(() => browser.execute(() => {
        const settings = document.querySelector('nav [data-icon="settings"]')?.closest("button");
        if (!settings) return false;
        settings.click();
        return true;
      }));
      const preference = await $("#app-language");
      await preference.waitForDisplayed();
      await browser.execute(value => {
        const select = document.getElementById("app-language");
        select.value = value;
        select.dispatchEvent(new Event("change", { bubbles: true }));
      }, locale);
      await browser.waitUntil(() => browser.execute(value => document.documentElement.lang === value, locale),
        { timeout: 5000, timeoutMsg: "The installed app did not apply the language selection." });
      await browser.execute(() => document.querySelector('nav [data-icon="session"]').closest("button").click());
      const offline = await login("after-stop");
      const offlineId = offline.session.id;
      await button("Start recording").click();
      await heading("Recording").waitForDisplayed({ timeout: 30_000 });
      await browser.waitUntil(() => journal(offlineId).objects.some(object => object.had_upload_error),
        { timeout: 90_000, interval: 1000, timeoutMsg: "Expected local evidence and a storage retry." });
      const offlineBeforeStop = server(offlineId);
      assert.equal(offlineBeforeStop.objects.length, 0);
      await screenshot("after-stop-recording");
      const offlineStop = await confirmStop();
      await queueSubmission();
      await browser.waitUntil(() => journal(offlineId).queued, { timeout: 20_000 });
      const offlineAfterStop = server(offlineId);
      assert.equal(offlineAfterStop.objects.length, 0);
      assert.equal(offlineAfterStop.manifest, null);
      await screenshot("after-stop-queued");
      storage = await pointStorageAtCluster();
      const after = await reconcile(offlineId);
      assert.ok(after.server.objects.every(item =>
        Date.parse(item.verifiedAt) >= Date.parse(offlineAfterStop.observedAt)));
      await screenshot("after-stop-submitted");
      await writeFile(path.join(report, "upload-after-stop.json"), JSON.stringify({
        qualification: "virtual-source", locale, admission: offline.session, beforeStop: offlineBeforeStop,
        stop: offlineStop, afterStopBeforeRestore: offlineAfterStop, ...after,
      }, null, 2));

      await button("Open another session").click();
      const online = await login("during-recording");
      const onlineId = online.session.id;
      assert.notEqual(onlineId, offlineId);
      await button("Start recording").click();
      await heading("Recording").waitForDisplayed({ timeout: 30_000 });
      let onlineBeforeStop;
      await browser.waitUntil(() => {
        onlineBeforeStop = server(onlineId);
        return fixtureSources.every(source =>
          onlineBeforeStop.objects.filter(item => item.source === source).length >= 2);
      }, { timeout: 100_000, interval: 1800, timeoutMsg: "Fewer than two receipts per source arrived during capture." });
      assert.equal(await $(".view-title").getText(), text("Recording"));
      assert.equal(onlineBeforeStop.manifest, null);
      await screenshot("during-recording-live-upload");
      const onlineStop = await confirmStop();
      await queueSubmission();
      const during = await reconcile(onlineId);
      assert.ok(onlineBeforeStop.objects.every(item =>
        Date.parse(item.verifiedAt) <= Date.parse(onlineBeforeStop.observedAt)));
      await screenshot("during-recording-submitted");
      await writeFile(path.join(report, "upload-during-recording.json"), JSON.stringify({
        qualification: "virtual-source", locale, admission: online.session, beforeStop: onlineBeforeStop,
        stop: onlineStop, ...during,
      }, null, 2));
      const reviewResult = JSON.parse(execFileSync("node", [
        "../scripts/demo-bench/reviewer-browser.mjs", onlineId,
        during.server.session.collectionId, offlineId, report,
      ], { encoding: "utf8", timeout: 120_000, env: process.env }));
      assert.equal(reviewResult.result, "pass");
      assert.equal(reviewResult.out_of_scope_session_status, 403);
      assert.equal(reviewResult.wrong_collection_status, 403);
    } catch (error) {
      await screenshot("failed").catch(() => {});
      throw error;
    } finally {
      await finishStorageForward(storage);
    }
  });
});
