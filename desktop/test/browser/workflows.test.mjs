import assert from "node:assert/strict";
import { after, before, test } from "node:test";
import { mkdir } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { chromium } from "playwright";
import { createServer } from "vite";

const sessionId = "649df1bc-da3e-4626-bb34-65a956bab4da";
const deadline = Math.floor(Date.now() / 1000) + 86400;
const root = fileURLToPath(new URL("../../", import.meta.url));
let server;
let browser;

before(async () => {
  server = await createServer({ root, logLevel: "error", server: { host: "127.0.0.1", port: 5173, strictPort: false, hmr: false } });
  await server.listen();
  browser = await chromium.launch({
    executablePath: process.env.PROCTORING_TEST_CHROMIUM || undefined,
    args: process.env.CI ? ["--no-sandbox"] : [],
  });
});

after(async () => {
  await browser?.close();
  await server?.close();
});

async function openApp(t, options = {}) {
  const page = await browser.newPage({ viewport: options.viewport ?? { width: 1000, height: 720 }, colorScheme: options.colorScheme ?? "light", locale: options.locale ?? "en-US" });
  page.setDefaultTimeout(7000);
  t.after(() => page.close());
  const errors = [];
  page.on("pageerror", error => errors.push(error));
  t.after(() => assert.deepEqual(errors, []));
  await page.addInitScript(({ sessionId, deadline, options }) => {
    if (options.languages) {
      Object.defineProperty(navigator, "languages", { configurable: true, value: options.languages });
    }
    const platform = options.platform ?? "macos";
    const session = {
      id: sessionId, status: "admitted", createdAt: deadline - 86400, recordingDeadline: deadline, uploadDeadline: deadline,
      pendingSegments: 0, confirmedSegments: 0, waitingRetrySegments: 0, interruptedSegments: 0, lastUploadError: null, submissionRequested: false,
    };
    Object.assign(session, options.savedSession ?? {});
    session.submissionRequested = options.queuedSubmission ?? false;
    if (options.recordingExpired) session.recordingDeadline = deadline - 86_410;
    if (options.uploadExpired) session.uploadDeadline = deadline - 86_401;
    const idle = { state: "idle", sessionId: null, lastError: null };
    const state = {
      calls: [],
      hold: [],
      release: {},
      platform,
      session,
      sessions: options.signedOut && !options.queuedSubmission && !options.savedSession ? [] : [session],
      authorization: options.signedOut ? { state: "signed_out", sessionId: null, message: "Sign in to continue." }
        : { state: "admitted", sessionId, message: "Admitted." },
      recorder: idle,
      policy: { sessionId, version: 1, required: options.required ?? false, canPublish: true,
        allowedSources: options.allowedSources ?? ["screen_share", "camera", "microphone", "system_audio"] },
      policyOnline: true,
      policyError: "",
      reviewerRequested: false,
      reviewerEnabled: false,
      reviewerConnectionLost: false,
      gaze: { state: "uncalibrated", backendAvailability: { available: true, reason: null } },
      macDevices: [
        { kind: "display", id: "display:10", label: "Main display" },
        { kind: "display", id: "display:20", label: "Second display" },
        { kind: "camera", id: "camera:a", label: "Built-in camera" },
        { kind: "camera", id: "camera:b", label: "External camera" },
        { kind: "microphone", id: "microphone:a", label: "Built-in microphone" },
        { kind: "microphone", id: "microphone:b", label: "USB microphone" },
      ],
      startError: "",
      storageBlocked: false,
      submissionPaused: options.queuedSubmission ?? false,
      liveTransfer: {},
      retryAt: null,
      admissionTemporarilyUnavailable: false,
      missingCredentialIds: options.missingCredential ? [session.id] : [],
      engineBusy: false,
      callbacks: {},
      nextCallback: 1,
      recordingGeneration: 0,
      previewUnavailable: [],
      previewImages: {},
    };
    window.testDesktop = state;
    function result(command, args) {
      switch (command) {
        case "desktop_status":
          return { machineMode: options.machineMode, version: "0.1.0", updateChannel: "stable", capture: { platform, state: "available" },
            authorization: state.authorization, integration: { state: "configured", blockers: [] },
            queuedEvents: 0, pendingEvidenceUploads: session.pendingSegments, confirmedEvidenceUploads: session.confirmedSegments };
        case "local_sessions":
          if (!state.submissionPaused && session.submissionRequested && !session.pendingSegments && session.status === "admitted") {
            session.status = "completed";
            session.submissionRequested = false;
            state.authorization = { state: "completed", sessionId: null, message: "Submitted." };
          }
          return state.sessions;
        case "upload_status": {
          const target = state.sessions.find(item => args.sessionId === item.id);
          if (!target) throw "Session unavailable.";
          return { sessionId: target.id, pendingBytes: target.pendingSegments * 8_000_000,
            confirmedBytes: target.confirmedSegments * 8_000_000, transferredBytes: 0, bytesPerSecond: 0,
            activeSegments: 0, sendingSegments: 0, nextRetryAt: state.retryAt, submissionLocked: false,
            submissionRequested: target.submissionRequested, submissionError: null, ...state.liveTransfer };
        }
        case "authorization_status": return state.authorization;
        case "recording_policy":
          if (state.policyError) throw state.policyError;
          return { policy: { ...state.policy, sessionId: args.sessionId,
            required: args.sessionId === sessionId && state.policy.required }, online: state.policyOnline };
        case "cancel_authorization":
          state.authorization = { state: "signed_out", sessionId: null, message: "Canceled." };
          return state.authorization;
        case "plugin:event|listen":
          state.closeCallback = args.handler;
          return 1;
        case "plugin:event|unlisten":
        case "close_participant_window": return null;
        case "begin_authorization":
          state.authorization = { state: "authorizing", sessionId: null, browserReady: true, message: "Finish in your browser." };
          return state.authorization;
        case "reopen_authorization": return null;
        case "retry_admission":
          if (state.admissionTemporarilyUnavailable) throw "Service unavailable.";
          state.sessions = [session];
          state.authorization = { state: "admitted", sessionId, message: "Session opened." };
          return state.authorization;
        case "restore_saved_authorization": {
          const target = state.sessions.find(item => item.id === args.sessionId);
          if (!target) throw "Session is not present in the local journal.";
          if (target.uploadDeadline <= Date.now() / 1000) {
            throw { code: "saved_upload_expired", detail: "The admitted upload deadline has passed; evidence remains preserved locally." };
          }
          if (state.missingCredentialIds.includes(target.id)) {
            throw { code: "saved_credential_missing", detail: "This session’s saved sign-in is missing. Its evidence is still on this device." };
          }
          state.authorization = { state: "admitted", sessionId: target.id, message: "Saved session restored." };
          return state.authorization;
        }
        case "create_local_session":
          state.sessions = [...state.sessions, { ...session, id: "local-draft-1", status: "draft" }];
          return state.sessions.at(-1);
        case "mac_capture_devices": return state.macDevices;
        case "windows_capture_devices":
          return { displays: Array.from({ length: 5 }, (_, index) => ({ id: `screen:${index}`, width: 1920, height: 1080 })),
            cameras: [{ id: "cam-w", label: "Windows camera" }, { id: "cam-w2", label: "Windows USB camera" }],
            microphones: [{ id: "mic-w", label: "Windows microphone" }, { id: "mic-w2", label: "Windows USB microphone" }] };
        case "linux_audio_devices":
          return [{ id: "mic", label: "Linux microphone", role: "microphone" },
            { id: "mic-2", label: "Linux USB microphone", role: "microphone" },
            { id: "monitor", label: "Linux system audio", role: "systemAudio", defaultMonitor: true }];
        case "linux_camera_devices":
          return [{ id: "cam-l", label: "Linux camera" }, { id: "cam-l2", label: "Linux USB camera" }];
        case "linux_capture_status":
          return { state: state.recorder.state,
            displayStreams: state.recorder.state === "recording" ? [{ sourceId: "display:0" }, { sourceId: "display:1" }] : [],
            activeAudio: state.recorder.audioSources ?? [],
            cameras: state.recorder.cameras ?? [], blockers: [] };
        case "mac_capture_status":
        case "windows_recording_status":
        case "linux_recording_status": return state.recorder;
        case "mac_capture_start":
        case "windows_recording_start":
        case "linux_start_recording":
          if (state.startError) throw state.startError;
          if (JSON.stringify(args.expectedPolicy) !== JSON.stringify(result("recording_policy", args).policy)) {
            throw { code: "policy_changed", detail: "The native session rules changed." };
          }
          if (args.expectedPolicy.required && (!args.reviewerLive || !state.policyOnline)) {
            throw "This session requires an online connection and live viewing.";
          }
          state.recorder = { state: "recording", sessionId: args.sessionId, lastError: null,
            recordingId: `recording-${++state.recordingGeneration}`,
            sessionRequired: args.expectedPolicy.required,
            ...(platform === "macos" ? { sourceIds: args.sourceIds } : {}),
            ...(platform === "windows" ? { displayIds: args.displayIds,
              cameras: result("windows_capture_devices").cameras.map(source => ({ ...source, sourceId: `camera:${source.id}` })),
              microphones: result("windows_capture_devices").microphones.map(source => ({ ...source, sourceId: `microphone:${source.id}` })),
              systemAudioCaptured: args.systemAudio, microphoneCaptured: args.microphone } : {}),
            ...(platform === "linux" ? {
              cameras: args.cameraDeviceIds.map(id => ({ id, sourceId: `camera:${id}` })),
              audioSources: args.audioSources.map(source => ({ ...source, sourceId: `${source.role}:${source.deviceId}`,
                label: result("linux_audio_devices").find(device => device.id === source.deviceId).label })),
            } : {}),
          };
          state.reviewerEnabled = args.reviewerLive;
          return state.recorder;
        case "read_recording_preview": {
          const recording = state.recorder;
          if (recording.state !== "recording" || args.recordingId !== recording.recordingId) return [];
          const ids = recording.sourceIds ?? [
            ...(recording.displayIds ?? ["display:0", "display:1"]),
            ...recording.cameras.map(source => source.sourceId),
            ...(recording.microphones ?? recording.audioSources).map(source => source.sourceId),
          ];
          return ids.filter(id => !id.startsWith("systemAudio") && !state.previewUnavailable.includes(id)).map((sourceId, index) => {
            if (sourceId.startsWith("microphone:")) return { kind: "audio", sourceId, level: 0.12 * (index + 1) };
            const camera = sourceId.startsWith("camera:");
            if (!state.previewImages[sourceId]) {
              const canvas = document.createElement("canvas");
              canvas.width = 320;
              canvas.height = 180;
              const context = canvas.getContext("2d");
              context.fillStyle = camera ? "#26364c" : "#e9edf1";
              context.fillRect(0, 0, canvas.width, canvas.height);
              context.fillStyle = camera ? "#e9edf1" : "#26364c";
              context.font = "15px sans-serif";
              context.fillText(camera ? `Camera ${index + 1} test frame` : `Display ${index + 1} test frame`, 18, 45);
              context.fillRect(18, 61, 172, 2);
              state.previewImages[sourceId] = canvas.toDataURL("image/jpeg");
            }
            return { kind: "video", sourceId, image: state.previewImages[sourceId] };
          });
        }
        case "mac_capture_stop":
        case "windows_recording_stop":
        case "linux_stop_recording":
          if (state.recorder.recordingId !== args.recordingId) throw { code: "recording_changed", detail: "The recording changed before it could be stopped." };
          state.recorder = idle;
          state.reviewerEnabled = false;
          if (state.sessions.length) session.pendingSegments = 2;
          return idle;
        case "mac_gaze_calibration_status":
        case "windows_gaze_calibration_status":
        case "linux_gaze_calibration_status": return state.gaze;
        case "mac_gaze_calibration_start":
          state.gaze = { ...state.gaze, state: "calibrating", sessionId: args.sessionId, displayId: args.displayId,
            nextTarget: "top_left", completedTargets: 0, totalTargets: 9, samplesPerTarget: [], requiredSamplesPerTarget: 12 };
          return state.gaze;
        case "mac_gaze_calibration_cancel":
          state.gaze = { ...state.gaze, state: "uncalibrated" };
          return state.gaze;
        case "set_reviewer_live":
          if (state.recorder.recordingId !== args.recordingId) throw "The recording changed before sharing.";
          if (!args.enabled && (state.recorder.sessionRequired || state.reviewerRequested)) {
            throw { code: "live_request_required", detail: "The server requires live sharing while the proctor’s request is active." };
          }
          state.reviewerEnabled = args.enabled;
          return result("reviewer_live_status");
        case "reviewer_live_status": {
          const recording = state.recorder;
          if (recording.state !== "recording") return { state: "idle", required: null, tracks: [] };
          const recordingId = recording.recordingId;
          const status = { recordingId, canPublish: true, sessionRequired: recording.sessionRequired };
          if (!state.reviewerEnabled) return { ...status, state: "disabled", required: null, tracks: [], message: "Live sharing is off for this recording." };
          if (state.reviewerConnectionLost) return { ...status, state: "failed", required: null, tracks: [],
            message: "Could not reach the server. Local recording continues. Live viewing will retry." };
          if (!state.reviewerRequested) return { ...status, state: "waiting", required: false, tracks: [], message: "Waiting for a live-view request from an authorized proctor." };
          const names = (kind, count) => Array.from({ length: count }, (_, index) => ({
            id: `${kind}:${index + 1}`, kind, number: index + 1,
          }));
          const tracks = recording.sourceIds ? [
            ...names("screen_share", recording.sourceIds.filter(id => id.startsWith("display:")).length),
            ...names("camera", recording.sourceIds.filter(id => id.startsWith("camera:")).length),
            ...names("microphone", recording.sourceIds.filter(id => id.startsWith("microphone:")).length),
            ...names("system_audio", +recording.sourceIds.includes("systemAudio:auto")),
          ] : [
            ...names("screen_share", recording.displayIds?.length ?? 2),
            ...names("camera", recording.cameras.length),
            ...names("microphone", recording.microphones?.length ?? recording.audioSources.filter(source => source.role === "microphone").length),
            ...names("system_audio", +(recording.systemAudioCaptured ?? recording.audioSources?.some(source => source.role === "systemAudio") ?? false)),
          ];
          return { ...status, state: "publishing", required: true, tracks, message: "Live sharing is active for these recording sources." };
        }
        case "retry_uploads":
          if (!state.storageBlocked) {
            session.confirmedSegments += session.pendingSegments;
            session.pendingSegments = 0;
            session.waitingRetrySegments = 0;
            session.lastUploadError = null;
            state.retryAt = null;
          }
          return null;
        case "set_submission_requested":
          if (session.status !== "admitted") throw "Session is closed.";
          session.submissionRequested = args.requested;
          return null;
        case "cleanup_session_files":
          if (session.status !== "completed") throw "A completed session receipt is required before removing local files.";
          return { manifest: { object_count: session.confirmedSegments }, cleanedSegments: 1 };
        case "plugin:updater|check": return { rid: 1, version: "0.2.0", currentVersion: "0.1.0", body: "Update notes" };
        case "install_signed_update":
          if (state.engineBusy) throw { code: "update_blocked", detail: "Native capture is still active." };
          return null;
        case "plugin:resources|close": return null;
        default: throw new Error(`Unexpected Tauri command: ${command}`);
      }
    }
    window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener: () => {} };
    window.__TAURI_INTERNALS__ = {
      transformCallback: callback => {
        const id = state.nextCallback++;
        state.callbacks[id] = callback;
        return id;
      },
      unregisterCallback: () => {},
      invoke: async (command, args) => {
        state.calls.push({ command, args: { ...args } });
        const hold = state.hold.indexOf(command);
        if (hold >= 0) {
          state.hold.splice(hold, 1);
          if (command === "local_sessions" || command === "recording_policy" || command === "authorization_status") {
            const old = structuredClone(result(command, args));
            await new Promise(resolve => { state.release[command] = resolve; });
            return old;
          }
          await new Promise(resolve => { state.release[command] = resolve; });
        }
        return structuredClone(result(command, args));
      },
    };
  }, { sessionId, deadline, options });
  await page.goto(server.resolvedUrls.local[0]);
  await page.getByRole("heading", { name: options.initialHeading
    ?? (options.signedOut ? "Sign in" : options.savedSession?.pendingSegments || options.queuedSubmission
      ? "Finish your session" : "Set up recording"), exact: true }).waitFor();
  return page;
}

const button = (root, name) => root.getByRole("button", { name, exact: true });
const view = (page, name) => button(page.getByRole("navigation"), name).click();
const dialog = (page, name) => page.getByRole("dialog", { name, exact: true });
const calls = (page, command) => page.evaluate(command => window.testDesktop.calls.filter(call => call.command === command), command);
const hold = (page, command) => page.evaluate(command => window.testDesktop.hold.push(command), command);
async function release(page, command) {
  await page.waitForFunction(command => Boolean(window.testDesktop.release[command]), command);
  await page.evaluate(command => window.testDesktop.release[command](), command);
}

async function screenshot(page, name) {
  const directory = process.env.PROCTORING_UI_SCREENSHOTS;
  if (!directory) return;
  await mkdir(directory, { recursive: true });
  await page.screenshot({ path: path.join(directory, `${name}.png`) });
}

async function assertWindow(page) {
  assert.equal(await page.evaluate(() => {
    const workspace = document.querySelector("main");
    return document.documentElement.scrollWidth <= innerWidth && workspace.scrollWidth <= workspace.clientWidth;
  }), true);
}

async function triggerClose(page) {
  await page.waitForFunction(() => window.testDesktop.closeCallback !== undefined);
  await page.evaluate(() => window.testDesktop.callbacks[window.testDesktop.closeCallback]({
    event: "participant:close-requested", id: 1, payload: null,
  }));
}

for (const [width, height, colorScheme] of [[1000, 720, "light"], [740, 560, "dark"], [1000, 720, "dark"], [740, 560, "light"]]) {
  test(`keyboard sign-in and setup at ${width} × ${height} in ${colorScheme} mode`, async t => {
    const page = await openApp(t, { signedOut: true, colorScheme, viewport: { width, height } });
    assert.equal(await page.getByRole("textbox").count(), 0);
    assert.equal(await page.getByRole("heading", { name: "Recording sources" }).count(), 0);
    const primary = button(page, "Continue in browser");
    const origin = await primary.boundingBox();
    await screenshot(page, `sign-in-${width}-${colorScheme}`);
    await button(page.getByRole("navigation"), "Settings").focus();
    await page.keyboard.press("Tab");
    assert.equal(await button(page, "Continue in browser").evaluate(node => node === document.activeElement), true);
    await page.keyboard.press("Enter");
    await page.keyboard.press("Enter");
    await page.getByRole("heading", { name: "Continue in your browser" }).waitFor();
    const reopen = button(page, "Open browser again");
    const handoff = await reopen.boundingBox();
    assert.ok(Math.abs(origin.x - handoff.x) <= 1 && Math.abs(origin.y - handoff.y) <= 1);
    assert.ok(origin.height >= 44 && handoff.height >= 44);
    await screenshot(page, `browser-handoff-${width}-${colorScheme}`);
    await reopen.click();
    assert.equal((await calls(page, "reopen_authorization")).length, 1);
    await button(page, "Cancel sign-in").click();
    await page.getByRole("heading", { name: "Sign in" }).waitFor();
    assert.deepEqual(await calls(page, "begin_authorization"), [{ command: "begin_authorization", args: {} }]);
    assert.equal((await calls(page, "cancel_authorization")).length, 1);
    await button(page, "Continue in browser").click();
    await button(page, "Cancel sign-in").waitFor();
    await page.evaluate(() => {
      const state = window.testDesktop;
      state.sessions = [state.session];
      state.authorization = { state: "admitted", sessionId: state.session.id };
    });
    const start = button(page, "Start recording");
    await page.waitForFunction(() => Array.from(document.querySelectorAll("button")).some(button =>
      button.textContent === "Start recording" && !button.disabled));
    assert.equal(await start.evaluate(node => node.getBoundingClientRect().height >= 44 && node.getBoundingClientRect().bottom <= innerHeight), true);
    await screenshot(page, `setup-${width}-${colorScheme}`);
    await assertWindow(page);
  });
}

test("guarded recording shutdown rejects stale confirmation and protects window close", async t => {
  const page = await openApp(t, { viewport: { width: 740, height: 560 }, colorScheme: "dark" });
  await hold(page, "mac_capture_start");
  await button(page, "Start recording").dblclick();
  await release(page, "mac_capture_start");
  await button(page, "Stop recording").waitFor();
  assert.equal((await calls(page, "mac_capture_start")).length, 1);
  await page.getByRole("meter", { name: "Built-in microphone input level" }).waitFor();
  await screenshot(page, "recording-740-dark");
  await triggerClose(page);
  const stop = dialog(page, "Stop recording?");
  await stop.waitFor();
  assert.equal(await button(stop, "Keep recording").evaluate(node => node === document.activeElement), true);
  await page.keyboard.press("Shift+Tab");
  assert.equal(await page.evaluate(() => !!document.activeElement.closest("dialog")), true);
  await page.keyboard.press("Escape");
  assert.equal((await calls(page, "mac_capture_stop")).length, 0);
  await button(page, "Stop recording").click();
  await page.evaluate(() => { window.testDesktop.recorder.recordingId = "new-recording-in-same-session"; });
  await button(stop, "Stop recording").click();
  await page.getByRole("alert").filter({ hasText: "The recording changed" }).waitFor();
  assert.equal((await calls(page, "close_participant_window")).length, 0);
  await page.waitForFunction(() => window.testDesktop.calls.filter(call => call.command === "mac_capture_status").length >= 4);
  await button(page, "Stop recording").click();
  await button(stop, "Stop recording").click();
  await page.getByRole("heading", { name: "Finish your session" }).waitFor();
  assert.equal(await button(page, "Submit session").isEnabled(), true);
  await triggerClose(page);
  const close = dialog(page, "Close Proctoring?");
  await close.waitFor();
  assert.equal(await button(close, "Keep Proctoring open").evaluate(node => node === document.activeElement), true);
  await button(close, "Close Proctoring").click();
  assert.equal((await calls(page, "close_participant_window")).length, 1);
  await assertWindow(page);
});

test("all recording sources have independent previews, including at the minimum window size", async t => {
  const page = await openApp(t, { viewport: { width: 740, height: 560 }, colorScheme: "dark" });
  assert.equal((await calls(page, "read_recording_preview")).length, 0);
  await button(page, "Start recording").click();
  const [start] = await calls(page, "mac_capture_start");
  assert.deepEqual(start.args.sourceIds, [
    "display:10", "display:20", "camera:a", "camera:b", "microphone:a", "microphone:b", "systemAudio:auto",
  ]);
  const images = page.getByRole("img", { name: /Recording preview from/ });
  const camera = page.getByRole("img", { name: "Recording preview from Built-in camera" });
  const usb = page.getByRole("meter", { name: "USB microphone input level" });
  await usb.waitFor();
  assert.equal(await images.count(), 4);
  const frames = await images.evaluateAll(nodes => nodes.map(node => node.src));
  assert.equal(new Set(frames).size, 4);
  const levels = await page.getByRole("meter").evaluateAll(nodes => nodes.map(node => node.value));
  assert.equal(new Set(levels).size, 2);
  await screenshot(page, "recording-all-sources-740-dark");

  await page.evaluate(() => { window.testDesktop.previewUnavailable = ["camera:a"]; });
  await page.getByText("No signal", { exact: true }).waitFor();
  assert.equal(await camera.count(), 0);
  assert.equal(await images.count(), 3);
  assert.equal(await usb.count(), 1);
  await page.evaluate(() => { window.testDesktop.previewUnavailable = []; });
  await camera.waitFor();

  await hold(page, "read_recording_preview");
  await page.waitForFunction(() => Boolean(window.testDesktop.release.read_recording_preview));
  const hide = button(page, "Hide preview");
  await hide.focus();
  await page.keyboard.press("Enter");
  assert.equal(await images.count(), 0);
  assert.equal(await usb.count(), 0);
  const hiddenRequests = (await calls(page, "read_recording_preview")).length;
  await release(page, "read_recording_preview");
  await page.waitForTimeout(500);
  assert.equal((await calls(page, "read_recording_preview")).length, hiddenRequests);
  assert.equal(await images.count(), 0);
  await page.keyboard.press("Enter");
  await camera.waitFor();
  assert.ok((await calls(page, "read_recording_preview")).every(call => call.args.recordingId === "recording-1"));
  await button(page, "Stop recording").click();
  await button(dialog(page, "Stop recording?"), "Stop recording").click();
  await page.getByRole("heading", { name: "Finish your session" }).waitFor();
  assert.equal(await images.count(), 0);
  await assertWindow(page);
});

test("storage outage, stale responses, queued submission, and receipt-backed cleanup", async t => {
  const page = await openApp(t);
  const restriction = "Could not reach the evidence storage. Check whether your network allows access to it.";
  await page.evaluate(restriction => {
    const state = window.testDesktop;
    state.session.pendingSegments = 2;
    state.session.waitingRetrySegments = 2;
    state.session.lastUploadError = restriction;
    state.session.lastUploadReason = { code: "storage_unavailable" };
    state.storageBlocked = true;
    state.retryAt = Date.now() / 1000 + 30;
  }, restriction);
  await page.getByRole("heading", { name: "Finish your session" }).waitFor();
  await page.getByText("Could not reach the evidence storage. Check your connection.", { exact: false }).waitFor();
  await screenshot(page, "upload-recovery-light");
  await button(page, "Submit session").click();
  const submit = dialog(page, "Submit this session?");
  assert.match(await submit.innerText(), new RegExp(sessionId));
  await page.keyboard.press("Escape");
  assert.equal((await calls(page, "set_submission_requested")).length, 0);
  await button(page, "Submit session").click();
  await button(submit, "Submit session").click();
  await page.getByText("Submission will follow the remaining uploads.", { exact: true }).waitFor();
  await button(page, "Cancel queued submission").click();
  await button(page, "Submit session").waitFor();
  await button(page, "Submit session").click();
  await button(submit, "Submit session").click();
  await page.getByText("Submission will follow the remaining uploads.", { exact: true }).waitFor();
  assert.equal(await button(page, "Clean up local files").count(), 0);
  await hold(page, "local_sessions");
  await page.waitForFunction(() => Boolean(window.testDesktop.release.local_sessions));
  await page.evaluate(() => { window.testDesktop.storageBlocked = false; });
  await button(page, "Retry uploads").click();
  await page.getByRole("heading", { name: "Session submitted" }).waitFor();
  await release(page, "local_sessions");
  assert.equal(await page.getByRole("heading", { name: "Session submitted" }).isVisible(), true);
  assert.deepEqual((await calls(page, "set_submission_requested")).map(({ args }) => args.requested), [true, false, true]);
  assert.equal((await calls(page, "cleanup_session_files")).length, 0);
  await screenshot(page, "submission-light");
  await view(page, "History");
  await page.getByRole("table").waitFor();
  await screenshot(page, "history-light");
  await button(page, "Clean up local files").click();
  await button(dialog(page, "Remove confirmed local files?"), "Cancel").click();
  assert.equal((await calls(page, "cleanup_session_files")).length, 0);
  await button(page, "Clean up local files").click();
  await button(dialog(page, "Remove confirmed local files?"), "Remove local files").click();
  await page.getByRole("status").filter({ hasText: "1 confirmed local file removed." }).waitFor();
  assert.deepEqual(await calls(page, "cleanup_session_files"), [{ command: "cleanup_session_files", args: { sessionId } }]);
  await button(page, "Save a local draft").click();
  await page.getByRole("heading", { name: "Draft", exact: true }).waitFor();
  assert.equal((await calls(page, "create_local_session")).length, 1);
});

test("admission retries the completed browser step without opening a fresh request", async t => {
  const page = await openApp(t, { signedOut: true });
  await button(page, "Continue in browser").click();
  await button(page, "Open browser again").waitFor();
  await page.evaluate(() => {
    window.testDesktop.authorization = { state: "error", sessionId: null,
      retryAdmission: true, message: "The Proctoring service is temporarily unavailable." };
  });
  const retry = button(page, "Retry opening session");
  await retry.waitFor();
  assert.equal(await page.getByRole("alert").count(), 1);
  await screenshot(page, "retry-admission");
  await retry.focus();
  await page.keyboard.press("Enter");
  await page.getByRole("heading", { name: "Set up recording" }).waitFor();
  assert.equal((await calls(page, "begin_authorization")).length, 1);
  assert.equal((await calls(page, "retry_admission")).length, 1);
});

test("an interrupted recording restores its admission and Record again opens setup", async t => {
  const page = await openApp(t, { signedOut: true, savedSession: { interruptedSegments: 1, pendingSegments: 1 } });
  await button(page, "Continue saved session").waitFor();
  await page.evaluate(() => {
    const state = window.testDesktop;
    state.authorization = { state: "admitted", sessionId: state.session.id, message: "Saved session restored." };
  });
  await page.getByText("1 interrupted segment kept on this device.", { exact: true }).waitFor();
  await page.getByRole("heading", { name: "Finish your session" }).waitFor();
  await button(page, "Record again").click();
  await page.getByRole("heading", { name: "Set up recording" }).waitFor();
  assert.equal((await calls(page, "mac_capture_start")).length, 0);
  assert.equal((await calls(page, "begin_authorization")).length, 0);
});

test("an interrupted submission restores after recording expires and before uploads expire", async t => {
  const page = await openApp(t, {
    signedOut: true, queuedSubmission: true, recordingExpired: true, savedSession: { pendingSegments: 1 },
  });
  await page.evaluate(() => {
    const state = window.testDesktop;
    state.authorization = { state: "admitted", sessionId: state.session.id, message: "Saved session restored." };
  });
  await page.getByText("Submission will follow the remaining uploads.", { exact: true }).waitFor();
  assert.equal(await button(page, "Record again").count(), 0);
  await page.evaluate(() => {
    const state = window.testDesktop;
    state.session.pendingSegments = 0;
    state.session.confirmedSegments = 1;
    state.submissionPaused = false;
  });
  await page.getByRole("heading", { name: "Session submitted" }).waitFor();
  assert.equal((await calls(page, "begin_authorization")).length, 0);
  assert.equal((await calls(page, "set_submission_requested")).length, 0);
});

test("canceling a replacement sign-in can return to the saved session", async t => {
  const page = await openApp(t);
  await button(page, "Change session").click();
  await button(page, "Continue in browser").click();
  await button(page, "Cancel sign-in").click();
  await button(page, "Continue saved session").click();
  const setup = page.getByRole("heading", { name: "Set up recording", exact: true });
  await setup.waitFor();
  assert.equal(await setup.evaluate(node => node === document.activeElement), true);
  assert.deepEqual(await calls(page, "restore_saved_authorization"), [{
    command: "restore_saved_authorization", args: { sessionId },
  }]);
});

test("History reports an expired upload window on the selected row", async t => {
  const page = await openApp(t, {
    signedOut: true, recordingExpired: true, uploadExpired: true, savedSession: { pendingSegments: 1 },
  });
  await view(page, "History");
  const row = page.getByRole("row").filter({ hasText: sessionId.slice(-8) });
  assert.ok((await row.innerText()).includes("Uploads expired"));
  await button(row, "Open session").click();
  await page.getByRole("alert").filter({ hasText: "Your local evidence is preserved." }).waitFor();
  await page.getByRole("heading", { name: "History" }).waitFor();
  assert.equal((await calls(page, "begin_authorization")).length, 0);
});

test("missing credentials keep the login recovery action and preserve local evidence", async t => {
  const page = await openApp(t, { signedOut: true, missingCredential: true, savedSession: { pendingSegments: 2 } });
  await button(page, "Continue saved session").click();
  await page.getByRole("alert").filter({ hasText: "Saved sign-in is unavailable" }).waitFor();
  const cause = await button(page, "Continue saved session").getAttribute("aria-describedby");
  assert.equal(await page.getByRole("alert").getAttribute("id"), cause);
  await page.getByRole("heading", { name: "Sign in" }).waitFor();
  assert.equal((await calls(page, "restore_saved_authorization"))[0].args.sessionId, sessionId);
  assert.equal(await page.evaluate(() => window.testDesktop.session.pendingSegments), 2);
  assert.equal((await calls(page, "begin_authorization")).length, 0);
  await screenshot(page, "saved-session-missing-credential");
});

test("a delayed session restore stays bound to the selected row and keeps later navigation", async t => {
  const page = await openApp(t);
  const other = "72c5f7e3-d746-4ef1-8eee-f5aee6db0e81";
  await page.evaluate(id => {
    const state = window.testDesktop;
    state.sessions = [state.session, { ...state.session, id, interruptedSegments: 1 }];
  }, other);
  await view(page, "History");
  const row = page.getByRole("row").filter({ hasText: other.slice(-8) });
  await row.waitFor();
  await hold(page, "restore_saved_authorization");
  await button(row, "Open session").evaluate(node => { node.click(); node.click(); });
  await page.waitForFunction(() => Boolean(window.testDesktop.release.restore_saved_authorization));
  assert.equal((await calls(page, "restore_saved_authorization")).length, 1);
  await view(page, "Session");
  assert.equal(await button(page, "Start recording").isDisabled(), true);
  await view(page, "Settings");
  await release(page, "restore_saved_authorization");
  await page.waitForFunction(id => window.testDesktop.authorization.sessionId === id, other);
  await page.getByRole("heading", { name: "Settings" }).waitFor();
  await view(page, "Session");
  await page.getByRole("heading", { name: "Finish your session" }).waitFor();
  assert.equal(await page.locator(".session-reference [title]").getAttribute("title"), other);
  assert.equal((await calls(page, "restore_saved_authorization"))[0].args.sessionId, other);
});

test("an old authorization poll cannot override a browser handoff and an expired attempt can restart", async t => {
  const page = await openApp(t, { signedOut: true });
  await hold(page, "authorization_status");
  await page.waitForFunction(() => Boolean(window.testDesktop.release.authorization_status));
  await button(page, "Continue in browser").evaluate(node => { node.click(); node.click(); });
  await button(page, "Open browser again").waitFor();
  await release(page, "authorization_status");
  await button(page, "Open browser again").waitFor();
  assert.equal((await calls(page, "begin_authorization")).length, 1);
  await page.evaluate(() => {
    window.testDesktop.authorization = { state: "error", sessionId: null, message: "Browser sign-in expired. Start sign-in again.", reason: { code: "authorization_expired" } };
  });
  await page.getByRole("alert").filter({ hasText: "Sign-in expired" }).waitFor();
  await button(page, "Continue in browser").click();
  await button(page, "Open browser again").waitFor();
  assert.equal((await calls(page, "begin_authorization")).length, 2);
});

test("the recording workspace shows bytes, measured speed, and queue ETA before Stop", async t => {
  const page = await openApp(t, { viewport: { width: 740, height: 560 }, colorScheme: "dark" });
  await button(page, "Start recording").click();
  await button(page, "Stop recording").waitFor();
  await page.evaluate(() => {
    const state = window.testDesktop;
    state.session.pendingSegments = 2;
    state.session.confirmedSegments = 1;
    state.liveTransfer = { activeSegments: 1, sendingSegments: 1, bytesPerSecond: 2_000_000, transferredBytes: 6_000_000 };
  });
  await page.getByText("2.0 MB/s", { exact: true }).waitFor();
  await page.getByText("5 sec", { exact: true }).waitFor();
  assert.equal(await page.getByRole("progressbar").getAttribute("value"), "8000000");
  await screenshot(page, "upload-during-recording-740-dark");
  assert.equal((await calls(page, "mac_capture_stop")).length, 0);
  await assertWindow(page);
});

test("a disconnected camera is removed from the roster and gaze returns with Escape", async t => {
  const page = await openApp(t);
  await page.getByText("Built-in camera", { exact: true }).waitFor();
  await page.evaluate(() => {
    window.testDesktop.macDevices = window.testDesktop.macDevices.filter(item => item.id !== "camera:a");
  });
  await button(page, "Refresh devices").click();
  await page.getByText("Built-in camera", { exact: true }).waitFor({ state: "hidden" });
  assert.equal(await button(page, "Start recording").isEnabled(), true);
  await button(page, "Start recording").click();
  await button(page, "Calibrate gaze").click();
  await dialog(page, "Look at the target").waitFor();
  await page.keyboard.press("Escape");
  await dialog(page, "Look at the target").waitFor({ state: "hidden" });
  assert.equal(await button(page, "Stop recording").isEnabled(), true);
  assert.equal((await calls(page, "mac_gaze_calibration_cancel")).length, 1);
});

test("a mandatory request shares all Linux sources and hides Stop across views", async t => {
  const page = await openApp(t, { platform: "linux" });
  await button(page, "Request camera access").waitFor();
  assert.equal((await calls(page, "linux_camera_devices")).length, 0);
  await button(page, "Request camera access").click();
  await page.getByText("Linux USB camera", { exact: true }).waitFor();
  assert.equal(await page.getByLabel("System audio", { exact: true }).inputValue(), "monitor");
  assert.equal(await page.getByRole("checkbox", { name: "Allow authorized proctors to view this recording live" }).isChecked(), true);
  await button(page, "Start recording").click();
  await button(page, "Stop recording").waitFor();
  const [start] = await calls(page, "linux_start_recording");
  assert.deepEqual(start.args.cameraDeviceIds, ["cam-l", "cam-l2"]);
  assert.deepEqual(start.args.audioSources.map(source => source.deviceId), ["mic", "mic-2", "monitor"]);
  assert.equal(start.args.reviewerLive, true);
  await page.getByText("Awaiting proctor", { exact: true }).waitFor();
  assert.equal(await button(page, "Stop sharing").count(), 0);
  await page.evaluate(() => { window.testDesktop.reviewerRequested = true; });
  await page.getByText("Sharing live", { exact: true }).waitFor();
  const sharing = page.locator(".section").filter({ has: page.getByRole("heading", { name: "Live viewing" }) });
  await sharing.getByText("The server requires live sharing while the proctor’s request is active.", { exact: true }).waitFor();
  assert.deepEqual(await sharing.getByRole("listitem").allTextContents(),
    ["Display 1", "Display 2", "Camera 1", "Camera 2", "Microphone 1", "Microphone 2", "System audio 1"]);
  assert.equal(await button(page, "Stop sharing").count(), 0);
  assert.equal(await button(page, "Turn off live viewing").count(), 0);
  await screenshot(page, "live-sharing-required-light");
  await view(page, "History");
  assert.equal(await button(page, "Stop sharing").count(), 0);
  await view(page, "Session");
  await page.evaluate(() => { window.testDesktop.reviewerRequested = false; });
  await page.getByText("Awaiting proctor", { exact: true }).waitFor();
  assert.equal(await sharing.getByRole("listitem").count(), 0);
  await button(page, "Turn off live viewing").click();
  await button(page, "Allow live viewing").waitFor();
  const [stop] = await calls(page, "set_reviewer_live");
  assert.deepEqual(stop.args, { recordingId: "recording-1", enabled: false });
  assert.equal((await calls(page, "linux_stop_recording")).length, 0);
});

test("disabling live viewing in setup keeps recording local when a proctor requests it", async t => {
  const page = await openApp(t);
  await page.getByRole("checkbox", { name: "Allow authorized proctors to view this recording live" }).uncheck();
  await page.evaluate(() => { window.testDesktop.reviewerRequested = true; });
  await button(page, "Start recording").click();
  await button(page, "Allow live viewing").waitFor();
  assert.equal(await button(page, "Stop sharing").count(), 0);
  assert.equal((await calls(page, "mac_capture_start"))[0].args.reviewerLive, false);
  await button(page, "Allow live viewing").click();
  await page.getByText("Sharing live", { exact: true }).waitFor();
  assert.equal(await button(page, "Stop sharing").count(), 0);
});

for (const [width, height, colorScheme] of [[1000, 720, "light"], [740, 560, "dark"], [1000, 720, "dark"], [740, 560, "light"]]) {
  test(`mandatory session journey at ${width} × ${height} in ${colorScheme} mode`, async t => {
    const page = await openApp(t, { required: true, colorScheme, viewport: { width, height } });
    const rules = page.getByRole("region", { name: "Live sharing required" });
    await rules.waitFor();
    const check = page.getByRole("checkbox", { name: /Allow authorized proctors/ });
    assert.equal(await check.count(), 0);
    assert.deepEqual(await rules.getByRole("listitem").allTextContents(), ["Displays", "Cameras", "Microphones", "System audio"]);
    const sources = page.getByRole("heading", { name: "Recording sources" });
    assert.ok((await rules.boundingBox()).y < (await sources.boundingBox()).y);
    await screenshot(page, `required-setup-${width}-${colorScheme}`);
    await assertWindow(page);
    const start = button(page, "Start recording");
    await button(page, "Change session").focus();
    await page.keyboard.press("Tab");
    assert.equal(await start.evaluate(node => node === document.activeElement), true);
    await page.keyboard.press("Enter");
    await page.getByText("Awaiting proctor", { exact: true }).waitFor();
    const [started] = await calls(page, "mac_capture_start");
    assert.equal(started.args.reviewerLive, true);
    assert.equal(started.args.expectedPolicy.required, true);
    assert.equal(started.args.expectedPolicy.sessionId, sessionId);
    const stop = button(page, "Stop recording");
    for (const phase of ["waiting", "failed", "publishing", "waiting"]) {
      await page.evaluate(phase => {
        const state = window.testDesktop;
        state.reviewerConnectionLost = phase === "failed";
        state.reviewerRequested = phase !== "waiting";
      }, phase);
      const label = { waiting: "Awaiting proctor", failed: "Sharing interrupted", publishing: "Sharing live" };
      await page.getByText(label[phase], { exact: true }).waitFor();
      assert.equal(await button(page, "Turn off live viewing").count(), 0);
      assert.equal(await button(page, "Stop sharing").count(), 0);
      assert.equal(await stop.isEnabled(), true);
      if (phase === "publishing") {
        await page.getByRole("meter", { name: "USB microphone input level" }).waitFor();
        assert.equal(await page.getByRole("img", { name: /Recording preview from/ }).count(), 4);
        await screenshot(page, `required-recording-${width}-${colorScheme}`);
      }
    }
    await assertWindow(page);
    await stop.focus();
    await page.keyboard.press("Enter");
    const confirm = dialog(page, "Stop recording?");
    await confirm.waitFor();
    const keep = button(confirm, "Keep recording");
    assert.equal(await keep.evaluate(node => node === document.activeElement), true);
    await page.keyboard.press("Escape");
    assert.equal(await stop.evaluate(node => node === document.activeElement), true);
    await page.keyboard.press("Enter");
    await page.keyboard.press("Tab");
    await page.keyboard.press("Enter");
    const retry = button(page, "Retry uploads");
    await retry.focus();
    await page.keyboard.press("Enter");
    const submit = button(page, "Submit session");
    await submit.focus();
    await page.keyboard.press("Enter");
    const submission = dialog(page, "Submit this session?");
    await submission.waitFor();
    await button(submission, "Submit session").focus();
    await page.keyboard.press("Enter");
    await page.getByRole("heading", { name: "Session submitted" }).waitFor();
    await screenshot(page, `required-submission-${width}-${colorScheme}`);
    await assertWindow(page);
    for (const destination of ["History", "Settings"]) {
      const tab = button(page.getByRole("navigation"), destination);
      await tab.focus();
      await page.keyboard.press("Enter");
      const heading = page.getByRole("heading", { name: destination, exact: true });
      await heading.waitFor();
      await page.waitForFunction(destination => document.activeElement.textContent === destination
        && document.activeElement.tagName === "H2", destination);
      await assertWindow(page);
    }
    assert.equal((await calls(page, "set_reviewer_live")).length, 0);
  });
}

test("mandatory rules block offline or unknown starts and recheck the displayed policy", async t => {
  const page = await openApp(t);
  const start = button(page, "Start recording");
  await hold(page, "mac_capture_start");
  await start.click();
  await page.waitForFunction(() => Boolean(window.testDesktop.release.mac_capture_start));
  await page.evaluate(() => {
    const state = window.testDesktop;
    state.policy.required = true;
    state.policy.version = 2;
    state.policy.allowedSources = ["screen_share"];
    state.policyOnline = false;
  });
  await release(page, "mac_capture_start");
  await page.getByRole("alert").filter({ hasText: "Verify this session’s rules" }).waitFor();
  const rules = page.getByRole("region", { name: "Live sharing required" });
  await rules.waitFor();
  assert.deepEqual(await rules.getByRole("listitem").allTextContents(), ["Displays"]);
  assert.equal(await start.isDisabled(), true);
  await page.evaluate(() => { window.testDesktop.policyError = "Session policy unavailable."; });
  await button(rules, "Retry policy check").click();
  await rules.getByRole("alert").filter({ hasText: "Verify this session’s rules before starting." }).waitFor();
  assert.equal(await start.isDisabled(), true);
  await page.evaluate(() => {
    window.testDesktop.policyError = "";
    window.testDesktop.policyOnline = true;
  });
  await button(page, "Retry policy check").click();
  await start.click();
  await button(page, "Stop recording").waitFor();
  const attempts = await calls(page, "mac_capture_start");
  assert.deepEqual(attempts.map(attempt => attempt.args.expectedPolicy.version), [1, 2]);
});

test("a rejected restart leaves updated rules and the next start action visible", async t => {
  const page = await openApp(t);
  await button(page, "Start recording").click();
  await button(page, "Stop recording").click();
  await button(dialog(page, "Stop recording?"), "Stop recording").click();
  await button(page, "Record again").click();
  await hold(page, "mac_capture_start");
  await button(page, "Start recording").click();
  await page.waitForFunction(() => Boolean(window.testDesktop.release.mac_capture_start));
  await page.evaluate(() => { window.testDesktop.policy.required = true; });
  await release(page, "mac_capture_start");
  await page.getByRole("region", { name: "Live sharing required" }).waitFor();
  await button(page, "Start recording").click();
  await button(page, "Stop recording").waitFor();
  assert.deepEqual((await calls(page, "mac_capture_start")).map(({ args }) => args.expectedPolicy.required),
    [false, false, true]);
});

test("optional sessions can start offline with a verified policy for that session", async t => {
  const page = await openApp(t);
  await page.evaluate(() => { window.testDesktop.policyOnline = false; });
  await page.getByText("Offline · using verified session rules.").waitFor();
  await page.getByRole("checkbox", { name: /Allow authorized proctors/ }).uncheck();
  await button(page, "Start recording").click();
  await button(page, "Stop recording").waitFor();
  const [started] = await calls(page, "mac_capture_start");
  assert.equal(started.args.expectedPolicy.sessionId, sessionId);
  assert.equal(started.args.reviewerLive, false);
});

test("a late policy response cannot change the rules shown for another session", async t => {
  const page = await openApp(t, { required: true });
  await page.getByRole("region", { name: "Live sharing required" }).waitFor();
  const otherSession = "c78cc08c-b66e-40c8-a9fc-3c801a014a01";
  await page.evaluate(id => {
    const state = window.testDesktop;
    state.sessions = [state.session, { ...state.session, id }];
  }, otherSession);
  await hold(page, "recording_policy");
  await page.waitForFunction(() => Boolean(window.testDesktop.release.recording_policy));
  await view(page, "History");
  const other = page.getByRole("row").filter({ hasText: otherSession.slice(-8) });
  await button(other, "Open session").click();
  const optional = page.getByRole("region", { name: "Live viewing", exact: true });
  await optional.getByRole("checkbox", { name: /Allow authorized proctors/ }).waitFor();
  await release(page, "recording_policy");
  await button(page, "Start recording").click();
  await button(page, "Stop recording").waitFor();
  const [started] = await calls(page, "mac_capture_start");
  assert.equal(started.args.expectedPolicy.required, false);
  assert.equal(started.args.expectedPolicy.sessionId, otherSession);
});

test("a server request arriving during a stop attempt keeps sharing enabled", async t => {
  const page = await openApp(t);
  await button(page, "Start recording").click();
  await button(page, "Turn off live viewing").waitFor();
  await hold(page, "set_reviewer_live");
  await button(page, "Turn off live viewing").click();
  await page.waitForFunction(() => typeof window.testDesktop.release.set_reviewer_live === "function");
  await page.evaluate(() => { window.testDesktop.reviewerRequested = true; });
  await release(page, "set_reviewer_live");
  await page.getByRole("alert").filter({ hasText: "The server requires live sharing" }).waitFor();
  await page.getByText("Sharing live", { exact: true }).waitFor();
  assert.equal(await button(page, "Stop sharing").count(), 0);
  assert.equal(await button(page, "Turn off live viewing").count(), 0);
  assert.equal(await page.evaluate(() => window.testDesktop.reviewerEnabled), true);
});

test("Windows offers all recorded sources and still blocks updates during capture", async t => {
  const page = await openApp(t, { platform: "windows" });
  await page.getByText("Display 5 · 1920 × 1080", { exact: true }).waitFor();
  await button(page, "Start recording").click();
  await button(page, "Stop recording").waitFor();
  const [start] = await calls(page, "windows_recording_start");
  assert.equal(start.args.displayIds.length, 5);
  assert.equal(start.args.captureAll, true);
  assert.deepEqual(start.args.cameraDeviceIds, ["cam-w", "cam-w2"]);
  assert.deepEqual(start.args.microphoneDeviceIds, ["mic-w", "mic-w2"]);
  await page.getByRole("meter", { name: "Windows USB microphone input level" }).waitFor();
  assert.equal(await page.getByRole("img", { name: /Recording preview from/ }).count(), 7);
  await screenshot(page, "recording-all-sources-1000-light");
  assert.equal(start.args.microphone, true);
  await page.evaluate(() => { window.testDesktop.reviewerRequested = true; });
  await page.getByText("Sharing live", { exact: true }).waitFor();
  assert.equal(await button(page, "Stop sharing").count(), 0);
  await page.getByText("Display 5", { exact: true }).waitFor();
  await page.getByText("Microphone 2", { exact: true }).waitFor();

  await view(page, "Settings");
  await button(page, "Check for updates").click();
  const install = button(page, "Install version 0.2.0");
  await install.waitFor();
  assert.equal(await install.isDisabled(), true);
  await screenshot(page, "updates-while-recording-light");
  await view(page, "Session");
  await button(page, "Stop recording").click();
  await button(dialog(page, "Stop recording?"), "Stop recording").click();
  await page.getByRole("heading", { name: "Finish your session" }).waitFor();
  await view(page, "Settings");
  await install.click();
  const confirm = dialog(page, "Install version 0.2.0?");
  await page.keyboard.press("Escape");
  assert.equal((await calls(page, "install_signed_update")).length, 0);
  await install.click();
  await page.evaluate(() => { window.testDesktop.engineBusy = true; });
  await button(confirm, "Install update").click();
  await page.getByRole("alert").filter({ hasText: "Finish the current session activity before installing." }).waitFor();
  assert.equal((await calls(page, "plugin:updater|download_and_install")).length, 0);
  await page.evaluate(() => { window.testDesktop.engineBusy = false; });
  await install.click();
  await button(confirm, "Install update").click();
  await page.getByRole("status").filter({ hasText: "Update installed." }).waitFor();
  const installs = await calls(page, "install_signed_update");
  assert.deepEqual(installs.map(call => call.args.rid), [1, 1]);
  assert.equal((await calls(page, "plugin:updater|download_and_install")).length, 0);
});

test("system language uses the first supported preference and falls back to English", async t => {
  const page = await openApp(t, { signedOut: true, languages: ["fr-CA", "ru-BY", "en-US"], initialHeading: "Вход" });
  assert.equal(await page.locator("html").getAttribute("lang"), "ru");
  await view(page, "Настройки");
  const select = page.getByLabel("Язык приложения");
  assert.equal(await select.inputValue(), "system");
  await page.evaluate(() => {
    Object.defineProperty(navigator, "languages", { value: ["de-DE", "fr-FR"] });
    window.dispatchEvent(new Event("languagechange"));
  });
  await page.getByRole("heading", { name: "Settings" }).waitFor();
  assert.equal(await page.locator("html").getAttribute("lang"), "en");
});

test("changing language keeps focus, translates existing feedback, and survives reload", async t => {
  const page = await openApp(t, { signedOut: true });
  await view(page, "Settings");
  await button(page, "Check for updates").click();
  await page.getByText("Version 0.2.0 is available.").waitFor();
  const select = page.locator("#app-language");
  await button(page, "Install version 0.2.0").focus();
  await page.keyboard.press("Shift+Tab");
  assert.equal(await select.evaluate(element => element === document.activeElement), true);
  await select.selectOption("ru");
  await page.getByText("Доступна версия 0.2.0.").waitFor();
  assert.equal(await select.evaluate(element => element === document.activeElement), true);
  assert.equal(await select.getAttribute("id"), "app-language");
  assert.equal((await calls(page, "plugin:updater|check")).length, 1);
  await page.reload();
  await page.getByRole("heading", { name: "Вход" }).waitFor();
  await view(page, "Настройки");
  assert.equal(await page.getByLabel("Язык приложения").inputValue(), "ru");
  await select.selectOption("en");
  await page.getByRole("heading", { name: "Settings" }).waitFor();
  assert.equal(await page.locator("html").getAttribute("lang"), "en");
});

for (const [width, height, colorScheme] of [[1000, 720, "light"], [740, 560, "dark"], [1000, 720, "dark"], [740, 560, "light"]]) {
  test(`Russian participant journey at ${width} × ${height} in ${colorScheme} mode`, async t => {
    const suffix = `${width}-${colorScheme}`;
    const page = await openApp(t, { signedOut: true, required: true, colorScheme, viewport: { width, height },
      locale: "ru-BY", initialHeading: "Вход" });
    const heading = name => page.getByRole("heading", { name, exact: true });
    await screenshot(page, `ru-sign-in-${suffix}`);
    const signIn = button(page, "Продолжить в браузере");
    await signIn.focus();
    await page.keyboard.press("Enter");
    await button(page, "Открыть браузер снова").waitFor();
    await page.evaluate(() => {
      const state = window.testDesktop;
      state.sessions = [state.session];
      state.authorization = { state: "admitted", sessionId: state.session.id };
    });
    await heading("Подготовка к записи").waitFor();
    const expectedDate = await page.evaluate(timestamp =>
      new Intl.DateTimeFormat("ru", { dateStyle: "medium", timeStyle: "short" }).format(timestamp * 1000), deadline);
    await page.getByText(`Запись доступна до ${expectedDate}`, { exact: true }).waitFor();
    await heading("Трансляция обязательна").waitFor();
    await assertWindow(page);
    await screenshot(page, `ru-setup-${suffix}`);
    await button(page, "Начать запись").click();
    await heading("Идёт запись").waitFor();
    await page.getByRole("img", { name: "Предпросмотр записи: Second display" }).waitFor();
    await page.getByRole("meter", { name: "Уровень сигнала: USB microphone" }).waitFor();

    await view(page, "Настройки");
    const selection = page.locator("#app-language");
    assert.equal(await page.getByLabel("Язык приложения").count(), 1);
    await selection.focus();
    await selection.selectOption("en");
    await page.getByText("Recording", { exact: true }).waitFor();
    assert.equal(await selection.evaluate(node => node === document.activeElement), true);
    assert.equal((await calls(page, "mac_capture_start")).length, 1);
    assert.equal((await calls(page, "mac_capture_stop")).length, 0);
    await selection.selectOption("ru");
    await button(page, "Проверить обновления").click();
    await button(page, "Установить версию 0.2.0").waitFor();
    assert.equal(await button(page, "Установить версию 0.2.0").isDisabled(), true);
    await screenshot(page, `ru-updates-${suffix}`);
    await view(page, "Сессия");
    await button(page, "Калибровать взгляд").click();
    const calibration = dialog(page, "Посмотрите на точку");
    await calibration.waitFor();
    await calibration.getByLabel("Посмотрите в верхний левый угол").waitFor();
    await screenshot(page, `ru-calibration-${suffix}`);
    await page.keyboard.press("Escape");
    await calibration.waitFor({ state: "hidden" });
    await page.evaluate(() => {
      const state = window.testDesktop;
      state.reviewerRequested = true;
      state.session.pendingSegments = 2;
      state.liveTransfer = { activeSegments: 1, sendingSegments: 1, bytesPerSecond: 2_000_000, transferredBytes: 6_000_000 };
    });
    await page.getByText("2,0 МБ/с", { exact: true }).waitFor();
    await page.getByText("5 с", { exact: true }).waitFor();
    await page.getByText("Идёт трансляция", { exact: true }).waitFor();
    await page.getByRole("listitem").filter({ hasText: "Микрофон 2" }).waitFor();
    await assertWindow(page);
    await screenshot(page, `ru-recording-${suffix}`);

    const stop = button(page, "Остановить запись");
    await stop.focus();
    await page.keyboard.press("Enter");
    const confirmation = dialog(page, "Остановить запись?");
    const keep = button(confirmation, "Продолжить запись");
    assert.equal(await keep.evaluate(node => node === document.activeElement), true);
    await screenshot(page, `ru-stop-${suffix}`);
    await page.keyboard.press("Escape");
    assert.equal(await stop.evaluate(node => node === document.activeElement), true);
    await page.keyboard.press("Enter");
    await page.keyboard.press("Tab");
    await page.keyboard.press("Enter");
    await heading("Завершение сессии").waitFor();
    await page.evaluate(() => {
      const state = window.testDesktop;
      state.liveTransfer = {};
      state.storageBlocked = true;
      state.session.lastUploadError = "Storage debug detail";
      state.session.lastUploadReason = { code: "storage_unavailable" };
      state.retryAt = Date.now() / 1000 + 30;
      state.session.interruptedSegments = 2;
    });
    await page.getByText(/Хранилище материалов недоступно.+Следующая попытка через .* с\./).waitFor();
    await page.getByText("На этом устройстве сохранено 2 прерванных фрагмента.").waitFor();
    await assertWindow(page);
    await screenshot(page, `ru-upload-recovery-${suffix}`);
    await button(page, "Отправить сессию").click();
    const submission = dialog(page, "Отправить эту сессию?");
    assert.match(await submission.innerText(), new RegExp(sessionId));
    await button(submission, "Отправить сессию").click();
    await page.getByText("Сессия будет отправлена после загрузки оставшихся материалов.").waitFor();
    await page.evaluate(() => { window.testDesktop.storageBlocked = false; });
    await button(page, "Повторить загрузку").click();
    await heading("Сессия отправлена").waitFor();
    await screenshot(page, `ru-submission-${suffix}`);
    await view(page, "История");
    await page.getByRole("columnheader", { name: "Дата создания" }).waitFor();
    await button(page, "Очистить локальные файлы").waitFor();
    await assertWindow(page);
    await screenshot(page, `ru-history-${suffix}`);

    await view(page, "Настройки");
    const install = button(page, "Установить версию 0.2.0");
    await install.click();
    const installDialog = dialog(page, "Установить версию 0.2.0?");
    await installDialog.waitFor();
    await screenshot(page, `ru-update-confirmation-${suffix}`);
    await page.keyboard.press("Escape");
    assert.equal((await calls(page, "install_signed_update")).length, 0);
    await install.click();
    await button(installDialog, "Установить обновление").click();
    await page.getByText("Обновление установлено.", { exact: true }).waitFor();
    assert.equal((await calls(page, "install_signed_update")).length, 1);
    assert.equal((await calls(page, "plugin:process|restart")).length, 0);
  });
}

test("Russian counts and legacy or unknown errors stay localizable", async t => {
  const page = await openApp(t, { locale: "ru", initialHeading: "Завершение сессии", savedSession: {
    pendingSegments: 1, interruptedSegments: 1, lastUploadError: "Legacy technical error",
  } });
  await page.getByText("На этом устройстве сохранён 1 прерванный фрагмент.").waitFor();
  for (const [count, output] of [
    [5, "На этом устройстве сохранено 5 прерванных фрагментов."],
    [11, "На этом устройстве сохранено 11 прерванных фрагментов."],
    [21, "На этом устройстве сохранён 21 прерванный фрагмент."],
  ]) {
    await page.evaluate(count => { window.testDesktop.session.interruptedSegments = count; }, count);
    await page.getByText(output, { exact: true }).waitFor();
  }
  await page.getByText(/Не удалось загрузить материалы/).waitFor();
  assert.equal(await page.getByText("Legacy technical error").count(), 0);
  await page.evaluate(() => {
    window.testDesktop.session.lastUploadReason = { code: "future_code" };
    window.testDesktop.liveTransfer = {
      submissionError: "Legacy submission detail", submissionErrorReason: { code: "future_submission_code" },
    };
  });
  await page.getByText(/Не удалось отправить сессию/).waitFor();
  await view(page, "Настройки");
  await page.getByText("Технические сведения", { exact: true }).click();
  await page.getByText("Legacy technical error").waitFor();
  await page.getByText("Legacy submission detail").waitFor();
});

test("message catalogs cover the same IDs and named parameters", async () => {
  const [{ en }, { ru }] = await Promise.all([
    server.ssrLoadModule("/src/locales/en.ts"), server.ssrLoadModule("/src/locales/ru.ts"),
  ]);
  assert.deepEqual(Object.keys(en).sort(), Object.keys(ru).sort());
  const parameters = template => [...template.matchAll(/\{(\w+)\}/g)].map(([, name]) => name).sort();
  for (const [id, template] of Object.entries(en)) {
    assert.ok(ru[id].trim(), id);
    assert.deepEqual(parameters(template), parameters(ru[id]), id);
  }
});

test("all desktop platforms apply organizer device minima without relaxing display rules", async t => {
  const page = await browser.newPage();
  t.after(() => page.close());
  await page.goto(server.resolvedUrls.local[0]);
  const results = await page.evaluate(async () => {
    const { startRecordingBlocker } = await import("/src/desktop-workflow.ts");
    const failures = [];
    for (const platform of ["windows", "macos", "linux"]) {
      for (let required = 0; required < 4; required++) {
        for (let present = 0; present < 4; present++) {
          for (const strict of [false, true]) {
            const policy = { devicePolicy: { require_camera: !!(required & 1), require_microphone: !!(required & 2), strict } };
            const check = (displays, rules) => startRecordingBlocker(
              { capture: { platform, state: "ready" } }, { recorder: null, linux: null },
              { status: "admitted", recordingDeadline: 4_000_000_000 },
              { displays, cameras: present & 1 ? [{}] : [], microphones: present & 2 ? [{}] : [] }, {}, rules);
            if ((!check([{}], policy)) !== ((present & required) === required)
                || (!check([{}], undefined)) !== (present === 3)
                || (platform !== "linux" && !check([], policy))) {
              failures.push({ platform, required, present, strict });
            }
          }
        }
      }
    }
    return failures;
  });
  assert.deepEqual(results, []);
});

test("managed workstations show remote recording and local stop without a login", async t => {
  const page = await openApp(t, { platform: "linux", machineMode: true, signedOut: true,
    initialHeading: "Managed workstation" });
  assert.equal(await button(page, "Sign in").count(), 0);
  assert.equal(await button(page, "Start recording").count(), 0);
  await page.evaluate(() => {
    const state = window.testDesktop;
    state.sessions = [state.session];
    state.authorization = { state: "admitted", sessionId: state.session.id };
    state.recorder = { state: "recording", sessionId: state.session.id, recordingId: "remote-1" };
  });
  await button(page, "Stop recording").waitFor();
  assert.equal((await calls(page, "begin_authorization")).length, 0);
  assert.equal((await calls(page, "linux_camera_devices")).length, 0);
  assert.equal((await calls(page, "linux_start_recording")).length, 0);
});
