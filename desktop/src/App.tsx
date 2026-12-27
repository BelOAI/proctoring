import { Fragment, useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { relaunch } from "@tauri-apps/plugin-process";
import { check, type Update } from "@tauri-apps/plugin-updater";
import { engine, type LocalSession, type GazeCalibrationStatus } from "./engine";
import { CalibrationDialog, ConfirmDialog, type Confirmation } from "./desktop-dialogs";
import {
  canSendEvidence, captureActive, capturePhase, deadlinePassed, effectiveSources,
  emptyDevices, emptySetup, finishCalibration, publisherActive,
  policyStartBlocker, readCapture, readDevices, readGaze, startCalibration, startRecording,
  startRecordingBlocker, stopRecording, supportsCapture,
  type Setup,
} from "./desktop-workflow";
import {
  DeviceSetup, Feedback, Section, SessionReference, SessionRules, SharingPanel,
  SignInView, type SignInAction,
} from "./participant-views";
import { EvidenceProgress } from "./evidence-progress";
import { useActions, useResource } from "./workflow-state";
import { RecordingPreview } from "./recording-preview";
import { describeFailure, fail, msg, pluralMessage, reasonMessage, useI18n, type LanguagePreference, type Message } from "./i18n";
import appIcon from "../src-tauri/icons/128x128.png";

const destinations = ["session", "history", "settings"] as const;
const platformNames: Record<string, string> = { macos: "macOS", windows: "Windows", linux: "Linux" };
type Destination = typeof destinations[number];
type Action = "auth" | "devices" | "start" | "stop" | "gaze" | "share" | "unshare"
  | "draft" | "close" | "updates" | "install" | `evidence:${string}`;

function App() {
  const { t, render, date, number, preference, setPreference } = useI18n();
  const desktop = useResource(engine.status, 5000);
  const auth = useResource(engine.authorizationStatus);
  const evidence = useResource(engine.sessions);
  const platform = desktop.value?.capture.platform ?? "";
  const native = supportsCapture(platform);
  const managed = desktop.value?.machineMode === true;
  const loadCapture = useCallback(() => readCapture(platform), [platform]);
  const loadGaze = useCallback(() => readGaze(platform), [platform]);
  const capture = useResource(platform ? loadCapture : null);
  const sharing = useResource(native ? engine.reviewerLiveStatus : null, 1000);
  const gaze = useResource(platform ? loadGaze : null);
  const { locks, pending, notices, report, run } = useActions<Action>();

  const [navigation, setNavigation] = useState<{ destination: Destination }>({ destination: "session" });
  const { destination } = navigation;
  const [chosenSession, setChosenSession] = useState("");
  const [lastRecorded, setLastRecorded] = useState("");
  const [resumeSetup, setResumeSetup] = useState("");
  const [signInView, setSignInView] = useState(false);
  const [authOperation, setAuthOperation] = useState<SignInAction | null>(null);
  const [restoreTarget, setRestoreTarget] = useState<{ id: string; from: Destination } | null>(null);
  const [devices, setDevices] = useState(emptyDevices);
  const [setup, setSetup] = useState<Setup>(emptySetup);
  const [livePreference, setLivePreference] = useState<{ sessionId: string; enabled: boolean } | null>(null);
  const [calibration, setCalibration] = useState<GazeCalibrationStatus | null>(null);
  const [confirmation, setConfirmation] = useState<Confirmation | null>(null);
  const [update, setUpdate] = useState<Update | null>(null);
  const updateCandidate = useRef<Update | null>(null);
  const devicesLoaded = useRef(false);
  const closeHandler = useRef<() => void>(() => {});
  const navigationVersion = useRef(0);

  const recorder = capture.value?.recorder;
  const recording = recorder?.state === "recording" && recorder.recordingId && recorder.sessionId
    ? { id: recorder.recordingId, sessionId: recorder.sessionId } : null;
  const active = captureActive(capture.value);
  const activePhase = pending.has("stop") ? "stopping"
    : capture.value?.linux?.portalConsent === "pending" ? "waitingPermission"
    : pending.has("start") ? "starting" : capturePhase(capture.value);
  const candidatePublisher = sharing.value;
  const publisher = recording && candidatePublisher?.recordingId === recording.id ? candidatePublisher : null;
  const sharingActive = publisherActive(publisher);
  const canDisableSharing = !sharing.error && publisher?.required === false && !publisher.sessionRequired;
  const sharingPhase = pending.has("unshare") ? "stoppingSharing"
    : publisher?.state === "publishing" ? "sharingLive"
    : publisher?.state === "starting" ? "connecting"
    : publisher?.state === "waiting" ? "awaitingProctor"
    : publisher?.state === "failed" ? "sharingInterrupted"
    : publisher?.sessionRequired ? "liveRequired" : recording && !publisher ? "checkingLive" : "sharingOff";

  const sessions = evidence.value ?? [];
  const sessionId = (active && recorder?.sessionId) || chosenSession || auth.value?.sessionId || lastRecorded;
  const session = sessions.find(item => item.id === sessionId);
  const authorizedSessionId = auth.value?.state === "admitted" ? auth.value.sessionId : null;
  const sessionAuthorized = Boolean(session && authorizedSessionId === session.id);
  const browserSignInActive = auth.value?.state === "authorizing" || auth.value?.state === "processing";
  const currentAuthAction = pending.has("auth") ? authOperation : null;
  const submitted = session?.status === "completed";
  const savedSession = session?.status === "admitted" || (signInView && submitted) ? session
    : sessions.find(item => item.id === auth.value?.savedSessionId)
      ?? sessions.find(item => item.status === "admitted" && !deadlinePassed(item.uploadDeadline) &&
        (!deadlinePassed(item.recordingDeadline) || item.submissionRequested || item.pendingSegments > 0
          || item.confirmedSegments > 0 || item.interruptedSegments > 0));
  const savedSessionError = authOperation === "restore" && restoreTarget?.from === "session"
    && restoreTarget.id === savedSession?.id && notices.auth?.error
    ? notices.auth.message
    : auth.value?.savedSessionId && auth.value.savedSessionId === savedSession?.id ? reasonMessage(auth.value.reason, msg("restoreFailed")) : undefined;
  const uploadSessionId = session?.id;
  const loadUpload = useCallback(() => engine.uploadStatus(uploadSessionId!), [uploadSessionId]);
  const uploadRead = useResource(uploadSessionId ? loadUpload : null, 1000);
  const upload = uploadRead.value?.sessionId === uploadSessionId ? uploadRead.value : null;
  const submissionQueued = !submitted && Boolean(upload?.submissionRequested ?? session?.submissionRequested);

  const postCapture = !active && Boolean(session && (submitted || resumeSetup !== session.id && (session.id === lastRecorded
    || session.pendingSegments || session.confirmedSegments || session.interruptedSegments || session.submissionRequested
    || deadlinePassed(session.recordingDeadline))));
  const policySessionId = native && !active && !signInView && !postCapture && sessionAuthorized && session?.status === "admitted"
    ? session.id : undefined;
  const loadPolicy = useCallback(() => engine.recordingPolicy(policySessionId!), [policySessionId]);
  const policyRead = useResource(policySessionId ? loadPolicy : null, 5000);
  const policyStatus = policyRead.value?.policy.sessionId === policySessionId ? policyRead.value : null;
  const policy = policyStatus?.policy;
  const wantsLiveViewing = Boolean(policy?.required || (policy?.canPublish
    && (livePreference?.sessionId === policy.sessionId ? livePreference.enabled : true)));
  const sources = effectiveSources(capture.value ?? { recorder: null, linux: null }, devices, t);
  const updateChannel = desktop.value?.updateChannel;
  const updateSupported = updateChannel === "staging" || updateChannel === "stable";

  useEffect(() => {
    if (authorizedSessionId) {
      setSignInView(false);
      setChosenSession(authorizedSessionId);
      if (!evidence.current.current?.some(item => item.id === authorizedSessionId)) {
        void evidence.refresh(true);
      }
    }
  }, [authorizedSessionId, evidence.current, evidence.refresh]);

  useEffect(() => {
    if (managed || !native || !auth.value?.sessionId || devicesLoaded.current) return;
    devicesLoaded.current = true;
    void run("devices", msg("checkingDevices"), async () => {
      try {
        const next = await readDevices(platform);
        setDevices(next);
        setSetup({ systemAudio: platform === "linux" ? next.defaultSystemAudio : platform === "virtual" ? "" : "default" });
      } catch (error) {
        throw fail(msg("deviceListFailed"), error);
      }
    });
  }, [auth.value?.sessionId, managed, native, platform, run]);

  useEffect(() => {
    if (recording?.sessionId) {
      setChosenSession(recording.sessionId);
      setLastRecorded(recording.sessionId);
    }
  }, [recording?.id, recording?.sessionId]);

  useEffect(() => {
    if (!recording) setCalibration(null);
  }, [recording?.id]);

  useEffect(() => {
    let disposed = false;
    let unsubscribe: (() => void) | undefined;
    void listen("participant:close-requested", () => closeHandler.current()).then(unlisten => {
      if (disposed) void Promise.resolve(unlisten()).catch(() => {});
      else unsubscribe = unlisten;
    }).catch(error => report("close", { ...describeFailure(error, msg("windowControlFailed")), error: true }));
    return () => { disposed = true; void Promise.resolve(unsubscribe?.()).catch(() => {}); };
  }, [report]);

  useEffect(() => () => { void updateCandidate.current?.close().catch(() => {}); }, []);

  useLayoutEffect(() => {
    if (navigationVersion.current === 0) return;
    document.querySelector("main")?.scrollTo(0, 0);
    document.querySelector<HTMLElement>(".view-title")?.focus({ preventScroll: true });
  }, [navigation]);

  function navigate(next: Destination) {
    navigationVersion.current++;
    setNavigation({ destination: next });
  }

  function runAuthorization(operation: SignInAction, task: () => Promise<Message | void>) {
    if (locks.current.has("auth")) return;
    setAuthOperation(operation);
    void run("auth", undefined, task, msg(operation === "restore" ? "restoreFailed" : operation === "retry" ? "authorizationRetry" : "signInFailed"));
  }

  function signIn() {
    const current = auth.current.current;
    if (["authorizing", "processing"].includes(current?.state ?? "")) return;
    runAuthorization("begin", async () => {
      auth.apply(await engine.beginAuthorization());
    });
  }

  function reopenSignIn() {
    const current = auth.current.current;
    if (current?.state !== "authorizing" || !current.browserReady) return;
    runAuthorization("reopen", engine.reopenAuthorization);
  }

  function retrySignIn() {
    if (!auth.current.current?.retryAdmission) return;
    runAuthorization("retry", async () => {
      auth.apply(await engine.retryAdmission());
    });
  }

  function openSavedSession(item: LocalSession) {
    if (locks.current.has("auth") || captureActive(capture.current.current) || locks.current.has("start")) return;
    if (item.status === "completed") {
      setSignInView(false);
      return;
    }
    const origin = navigationVersion.current;
    setRestoreTarget({ id: item.id, from: destination });
    runAuthorization("restore", async () => {
      const restored = await engine.restoreSavedAuthorization(item.id);
      if (restored.state !== "admitted" || restored.sessionId !== item.id) {
        throw fail(msg("restoreFailed"));
      }
      auth.apply(restored);
      setChosenSession(item.id);
      setResumeSetup("");
      setSignInView(false);
      if (navigationVersion.current === origin) navigate("session");
    });
  }

  function cancelSignIn() {
    if (auth.current.current?.state !== "authorizing") return;
    runAuthorization("cancel", async () => {
      auth.apply(await engine.cancelAuthorization());
      return msg("signInCanceled");
    });
  }

  function refreshDevices() {
    if (captureActive(capture.current.current) || locks.current.has("start")) return;
    void run("devices", platform === "linux" ? msg("waitingCamera") : msg("refreshingDevices"), async () => {
      const next = await readDevices(platform);
      const cameras = platform === "linux" ? await engine.linuxCameraDevices() : next.cameras;
      setDevices({ ...next, cameras, cameraChecked: true });
      devicesLoaded.current = true;
      return msg("devicesRefreshed");
    });
  }

  const evidenceBusy = [...pending].some(key => key.startsWith("evidence:"));
  const startBlock = capture.error ? "refreshRecorderBeforeStart"
    : pending.has("install") || currentAuthAction || evidenceBusy ? "waitOperation"
    : pending.has("devices") ? "checkingDevicesBlock"
    : !sessionAuthorized ? "signInBeforeStart"
    : startRecordingBlocker(desktop.value, capture.value, session, devices, setup, policy)
      || policyStartBlocker(policyStatus, policyRead.error);

  function beginRecording() {
    if (!session || !policy || startBlock || locks.current.has("install") || locks.current.has("auth") || captureActive(capture.current.current)
      || auth.current.current?.state !== "admitted" || auth.current.current.sessionId !== session.id
      || [...locks.current].some(key => key.startsWith("evidence:"))) return;
    const id = session.id;
    void run("start", msg("startRecordingBusy"), async () => {
      report("stop", {});
      try {
        await startRecording(platform, id, devices, setup, wantsLiveViewing, policy);
        setResumeSetup("");
        setLastRecorded(id);
        return msg("recordingStarted");
      } finally {
        void policyRead.refresh(true);
        await capture.refresh(true);
        void gaze.refresh(true);
        void evidence.refresh(true);
      }
    }, msg("recordingFailedHelp"));
  }

  function requestStop() {
    if (!recording || locks.current.has("stop")) return;
    const target = recording.id;
    setConfirmation({
      title: msg("stopRecordingQuestion"), detail: msg("stopRecordingDetail"),
      cancel: msg("keepRecording"), confirm: msg("stopRecording"), caution: true,
      execute: () => void run("stop", msg("savingSegments"), async () => {
        if (capture.current.current?.recorder?.recordingId !== target) throw fail(msg("recordingChangedCheck"));
        const result = await stopRecording(platform, target).catch(error => {
          void capture.refresh(true);
          throw error;
        });
        capture.apply({ recorder: result, linux: null });
        setCalibration(null);
        navigate("session");
        void capture.refresh(true);
        void sharing.refresh(true);
        void evidence.refresh(true);
        if (result.lastError) throw fail(msg("recordingFailedHelp"), result.lastError);
        return msg("recordingStopped");
      }, msg("stopFailed")),
    });
  }

  function stopRawCapture() {
    void run("stop", msg("stoppingScreen"), async () => {
      await engine.linuxEndRawCapture();
      await capture.refresh(true);
      return msg("screenStopped");
    }, msg("stopFailed"));
  }

  function changeSharing(enabled: boolean) {
    const target = recording?.id;
    if (!target || (!enabled && !canDisableSharing) || locks.current.has("stop") || locks.current.has("share") || locks.current.has("unshare")) return;
    void run(enabled ? "share" : "unshare", enabled ? msg("enablingLive") : msg("stoppingLive"), async () => {
      if (capture.current.current?.recorder?.recordingId !== target) throw fail(msg("recordingChanged"));
      try {
        sharing.apply(await engine.setReviewerLive(target, enabled));
      } finally {
        void sharing.refresh(true);
      }
      return enabled ? msg("liveEnabled") : msg("liveDisabled");
    }, msg("sharingActionFailed"));
  }

  function toggleCalibration() {
    if (!recording || !gaze.value?.backendAvailability.available) return;
    const target = sources.displays.find(item => item.id === gaze.value?.displayId) ?? sources.displays[0];
    if (!target) return;
    void run("gaze", msg("openingCalibration"), async () => {
      const result = await startCalibration(platform, recording.sessionId, target.id);
      gaze.apply(result);
      setCalibration(result);
    }, msg("calibrationActionFailed"));
  }

  const calibrationStatus = calibration && (gaze.value?.sessionId === calibration.sessionId ? gaze.value : calibration);
  function closeCalibration() {
    if (!calibrationStatus) return;
    void run("gaze", msg("closingCalibration"), async () => {
      await finishCalibration(platform, calibrationStatus.state === "calibrated");
      setCalibration(null);
      void gaze.refresh(true);
      return msg("returnedToRecording");
    }, msg("calibrationActionFailed"));
  }

  function evidenceBlock(item: LocalSession, cleanup: boolean) {
    if (locks.current.has("start") || locks.current.has("stop") || captureActive(capture.current.current)) return "stopBeforeContinue";
    if (locks.current.has("install")) return "waitUpdate";
    if (locks.current.has("auth")) return "waitSignIn";
    if (cleanup) return item.status === "completed" ? "" : "receiptRequired";
    if (!canSendEvidence(item)) return "sessionClosed";
    if (deadlinePassed(item.uploadDeadline)) return "uploadDeadlinePassedBlock";
    return "";
  }

  function retryUploads(item: LocalSession) {
    if (!canSendEvidence(item) || deadlinePassed(item.uploadDeadline) || locks.current.has("install")) return;
    void run(`evidence:${item.id}`, msg("wakingQueue"), async () => {
      await engine.retryUploads(item.id);
      await Promise.all([evidence.refresh(true), uploadRead.refresh(true)]);
      return msg("retryRequested");
    }, msg("retryUploadsFailed"));
  }

  function cancelSubmission(item: LocalSession) {
    void run(`evidence:${item.id}`, msg("cancelingSubmission"), async () => {
      await engine.setSubmissionRequested(item.id, false);
      await Promise.all([evidence.refresh(true), uploadRead.refresh(true)]);
      return msg("submissionCanceled");
    }, msg("submissionRequestFailed"));
  }

  function confirmEvidence(item: LocalSession, cleanup: boolean) {
    if (evidenceBlock(item, cleanup) || (!cleanup && submissionQueued)) return;
    const key = `evidence:${item.id}` as const;
    setConfirmation({
      title: cleanup ? msg("removeFilesQuestion") : msg("submitQuestion"),
      detail: msg(cleanup ? "removeFilesDetail" : "submitDetail", { session: item.id }),
      confirm: cleanup ? msg("removeLocalFiles") : msg("submitSession"),
      caution: cleanup,
      execute: () => void run(key, cleanup ? msg("checkingReceipt") : msg("savingSubmission"), async () => {
        const list = await evidence.refresh(true);
        const current = list?.find(row => row.id === item.id);
        if (!current) throw fail(msg("confirmSessionFailed"));
        const reason = evidenceBlock(current, cleanup);
        if (reason) throw fail(msg(reason));
        if (cleanup) {
          const result = await engine.cleanupSessionFiles(current.id);
          await evidence.refresh(true);
          return pluralMessage("filesRemoved", result.cleanedSegments);
        }
        if (current.submissionRequested) throw fail(msg("submissionAlreadyQueued"));
        await engine.setSubmissionRequested(current.id, true);
        await Promise.all([evidence.refresh(true), uploadRead.refresh(true)]);
      }, msg(cleanup ? "cleanupFailed" : "submissionRequestFailed")),
    });
  }

  function checkUpdates() {
    if (!updateSupported || locks.current.has("install")) return;
    void run("updates", msg("checkingUpdates"), async () => {
      await updateCandidate.current?.close();
      updateCandidate.current = null;
      setUpdate(null);
      const candidate = await check();
      updateCandidate.current = candidate;
      setUpdate(candidate);
      return candidate ? msg("versionAvailable", { version: candidate.version }) : msg("upToDate");
    }, msg("updateCheckFailed"));
  }

  const installBlocked = active || sharingActive || pending.has("start") || pending.has("stop") || pending.has("share")
    || pending.has("unshare") || pending.has("updates") || evidenceBusy;
  function askInstall() {
    if (!update || installBlocked) return;
    const candidate = update;
    setConfirmation({
      title: msg("installVersionQuestion", { version: candidate.version }), detail: msg("installDetail"),
      confirm: msg("installUpdate"),
      execute: () => void run("install", msg("preparingUpdate"), async () => {
        if (updateCandidate.current !== candidate || captureActive(capture.current.current)
          || publisherActive(sharing.current.current) || locks.current.has("start")
          || locks.current.has("share") || [...locks.current].some(key => key.startsWith("evidence:"))) {
          throw fail(msg("installBlocked"));
        }
        await engine.checkUpdateSafety();
        await candidate.downloadAndInstall(event => {
          if (event.event === "Started") report("install", { message: msg("downloadingUpdate") });
          if (event.event === "Finished") report("install", { message: msg("updateVerified") });
        });
        updateCandidate.current = null;
        setUpdate(null);
        if (platform !== "windows") await relaunch();
        return msg("updateInstalled");
      }, msg("updateInstallFailed")),
    });
  }

  function postponeUpdate() {
    if (!update || locks.current.has("install")) return;
    void run("updates", msg("postponingUpdate"), async () => {
      await update.close();
      updateCandidate.current = null;
      setUpdate(null);
      report("install", {});
      return msg("updatePostponed");
    });
  }

  function requestClose() {
    if (recording) {
      requestStop();
      return;
    }
    if (active || pending.has("start") || pending.has("stop")) {
      report("close", { message: msg("closeBlocked"), error: true });
      return;
    }
    const waiting = evidence.current.current?.some(item => item.pendingSegments > 0 || item.submissionRequested);
    if (waiting || evidence.error || !evidence.current.current) {
      setConfirmation({
        title: msg("closeQuestion"), detail: msg("closeDetail"),
        cancel: msg("keepOpen"), confirm: msg("closeApp"),
        execute: () => void run("close", msg("closingApp"), () => engine.closeWindow(true), msg("closeFailed")),
      });
    } else {
      void run("close", msg("closingApp"), () => engine.closeWindow(false), msg("closeFailed"));
    }
  }
  closeHandler.current = requestClose;

  const shareNotice = pending.has("unshare") ? notices.unshare
    : notices.share?.error ? notices.share : notices.unshare?.message ? notices.unshare
      : notices.share;
  const deviceLocked = pending.has("devices") || pending.has("start") || pending.has("install");
  const actionKey = session ? `evidence:${session.id}` as const : null;
  const evidenceReason = session && !submitted ? evidenceBlock(session, false) : "";
  const submissionHint = submissionQueued
    ? session?.pendingSegments ? "submissionAfterUploads" : "waitingSubmitConfirmation"
    : session?.pendingSegments ? "uploadsInBackground" : "readyToSubmit";
  const evidenceLocked = actionKey !== null && pending.has(actionKey);
  const showSession = managed || active || pending.has("start") || (!signInView && (sessionAuthorized || submitted));
  const previousShowSession = useRef(showSession);
  useLayoutEffect(() => {
    if (destination === "session" && showSession && !previousShowSession.current) {
      document.querySelector<HTMLElement>(".view-title")?.focus({ preventScroll: true });
    }
    previousShowSession.current = showSession;
  }, [destination, showSession]);
  const title = submitted ? "sessionSubmitted" : active || pending.has("start") ? activePhase
    : postCapture ? "finishSession" : "setupRecording";

  const displayingSession = destination === "session" && showSession;
  const recordingStep = active || pending.has("start") || pending.has("stop");
  const canResumeRecording = Boolean(session && postCapture && !submitted && !deadlinePassed(session.recordingDeadline)
    && sessionAuthorized && !currentAuthAction && !submissionQueued && !upload?.submissionLocked);
  const sharingControl = recording && canDisableSharing && (sharingActive || pending.has("unshare"));
  const headerTitle = displayingSession ? managed && !recordingStep && !postCapture ? "managedWorkstation" : title : destination;

  return <div className="app-shell">
    <div className="app-bar">
      <div className="wordmark"><img src={appIcon} width="28" height="28" alt="" /><span>Proctoring</span></div>
      <nav aria-label={t("workspace")}>
        {destinations.map(item => <button type="button" key={item} aria-current={destination === item ? "page" : undefined}
          onClick={() => navigate(item)}><span className="nav-icon" data-icon={item.toLowerCase()} aria-hidden="true"><i /></span>{t(item)}</button>)}
      </nav>
      <div className="toolbar-actions">
        <div className="status-strip" role="status" aria-label={t("captureAndSharing")}>
          <span className="status-item"><i data-tone={active ? "recording" : "idle"} />{capture.value ? activePhase === "idle" ? t("recordingOff") : t(activePhase) : t("checkingRecorder")}</span>
          <span className="status-item"><i data-tone={sharingPhase === "sharingLive" ? "sharing" : sharingActive ? "attention" : "idle"} />{t(sharingPhase)}</span>
        </div>
        {sharingControl && <button type="button" className="stop-share-button" disabled={pending.has("unshare")} onClick={() => changeSharing(false)}>
          {pending.has("unshare") ? t("stopSharingBusy") : t("stopSharing")}
        </button>}
      </div>
    </div>

    <main className={`workspace ${destination === "session" && !showSession ? "workspace-signin" : ""}`}>
      <div className="content">
        {(destination !== "session" || showSession) && <header className="page-header">
          <h2 className="view-title" tabIndex={-1}>{t(headerTitle)}</h2>
          {displayingSession && session && <SessionReference session={session} />}
        </header>}
        <Feedback notice={notices.close} />
        {destination !== "session" && notices.unshare?.error && <Feedback notice={notices.unshare} />}
        {((!desktop.value && desktop.error) || capture.error) && <div className="notice error" role="alert">
          <span>{t("recorderRefreshFailed")}</span>
          <button type="button" className="text-button" onClick={() => { void desktop.refresh(true); void capture.refresh(true); }}>{t("refresh")}</button>
        </div>}
        {destination === "session" && (!showSession ? <SignInView authorization={auth.value}
          configured={desktop.value ? desktop.value.integration.state !== "not_configured" : null}
          action={currentAuthAction} savedSession={savedSession} focusOnEntry={signInView}
          signIn={signIn} cancel={cancelSignIn} reopen={reopenSignIn} retry={retrySignIn}
          returnToSession={() => { if (savedSession) openSavedSession(savedSession); }}
          savedSessionError={currentAuthAction ? undefined : savedSessionError}
          notice={auth.error ? { message: auth.error.message.id === "operationFailed" ? msg("signInFailed") : auth.error.message, error: true }
            : authOperation !== "restore" ? notices.auth : undefined} /> : <>
          {!submitted && <Feedback notice={notices.stop?.message ? notices.stop : recording && !notices.start?.error ? undefined : notices.start} />}
          {recorder?.lastError && <p className="notice error" role="alert">{t("recordingFailedHelp")}</p>}
          {recordingStep ? <>
            {recording ? <div className="recording-layout">
              <RecordingPreview key={recording.id} recordingId={recording.id} sources={sources} />
              <div className="recording-controls">
                <SharingPanel status={publisher} canDisable={canDisableSharing} setEnabled={changeSharing}
                  busy={pending.has("stop") || pending.has("share") || pending.has("unshare")} notice={shareNotice} />
                {session && <Section title={t("evidenceUploads")}>
                  <EvidenceProgress compact session={session} upload={upload} error={uploadRead.error} />
                  {session.pendingSegments > 0 && session.lastUploadError && !deadlinePassed(session.uploadDeadline)
                    && <button type="button" disabled={evidenceLocked} onClick={() => retryUploads(session)}>{t("retryUploads")}</button>}
                  {actionKey && <Feedback notice={notices[actionKey]} />}
                </Section>}
                <Section title={t("gazeCalibration")} description={gaze.value && !gaze.value.backendAvailability.available ? t("gazeUnavailableHelp") : undefined}>
                  <button type="button" disabled={!gaze.value?.backendAvailability.available || !sources.displays.length || pending.has("gaze")}
                    onClick={toggleCalibration}>{t("calibrateGaze")}</button>
                  <Feedback notice={notices.gaze} />
                </Section>
              </div>
            </div> : <p className="muted">{activePhase === "waitingPermission"
              ? t("respondPermission") : t("waitRecorderStep")}</p>}
          </> : postCapture && session ? <>
            <Section title={submitted ? t("evidenceReceived") : t("evidenceUploads")}
              description={!submitted && session.pendingSegments > 0 ? t("keepOpenUploading") : undefined}>
              <EvidenceProgress session={session} upload={upload} error={uploadRead.error} />
              {actionKey && <Feedback notice={notices[actionKey]} />}
              {evidence.error && <p className="notice error" role="alert">{t("historyRefreshFailed")}</p>}
            </Section>
          </> : managed ? <p role="status">{t("managedWaiting")}</p> : <>
            {policySessionId && <SessionRules status={policyStatus} error={policyRead.error} deadline={session?.recordingDeadline ?? 0}
              busy={pending.has("start")} share={wantsLiveViewing}
              onShare={enabled => setLivePreference({ sessionId: policySessionId, enabled })}
              retry={() => void policyRead.refresh(true)} />}
            <DeviceSetup policy={policy} platform={platform} setup={setup} devices={devices} busy={deviceLocked}
              onChange={change => setSetup(current => ({ ...current, ...change }))} refresh={refreshDevices} notice={notices.devices} />
          </>}
        </>)}
        {destination === "history" && <>
          {evidence.error && <p className="notice error" role="alert">{t("historyRefreshFailed")}</p>}
          {browserSignInActive && <p className="notice">{t("finishSignInHistory")}</p>}
          <Section title={t("sessions")} action={<button type="button" onClick={() => void evidence.refresh(true)}>{t("refreshHistory")}</button>}>
            {sessions.some(item => item.status !== "draft") ? <div className="table-container">
              <table className="history-table">
                <thead><tr><th scope="col">{t("session")}</th><th scope="col">{t("created")}</th><th scope="col">{t("status")}</th><th scope="col"><span className="sr-only">{t("actions")}</span></th></tr></thead>
                <tbody>{sessions.filter(item => item.status !== "draft").map(item => {
                  const notice = notices[`evidence:${item.id}`];
                  const rowRestore = authOperation === "restore" && restoreTarget?.from === "history" && restoreTarget.id === item.id;
                  return <Fragment key={item.id}>
                    <tr>
                      <th scope="row"><span title={item.id}>{item.id.slice(-8)}</span></th>
                      <td>{date(item.createdAt)}</td>
                      <td><span className="table-state" data-complete={item.status === "completed"}>{item.status === "completed"
                        ? t("submitted") : item.submissionRequested && !deadlinePassed(item.uploadDeadline) ? t("submissionQueued")
                        : item.pendingSegments > 0 ? deadlinePassed(item.uploadDeadline)
                          ? t("uploadsExpired") : t("uploadsPending") : t("open")}</span></td>
                      <td className="table-actions">
                        {item.status === "completed" ? <button type="button" disabled={Boolean(evidenceBlock(item, true)) || pending.has(`evidence:${item.id}`)}
                          onClick={() => confirmEvidence(item, true)}>{t("cleanupLocalFiles")}</button>
                          : <button type="button" disabled={recordingStep || Boolean(currentAuthAction) || browserSignInActive}
                            onClick={() => openSavedSession(item)}>{rowRestore && currentAuthAction ? t("openingSessionBusy") : t("openSession")}</button>}
                      </td>
                    </tr>
                    {notice?.message && <tr className="table-feedback"><td colSpan={4}><Feedback notice={notice} /></td></tr>}
                    {rowRestore && notices.auth?.error && <tr className="table-feedback"><td colSpan={4}><Feedback notice={notices.auth} /></td></tr>}
                  </Fragment>;
                })}</tbody>
              </table>
            </div> : <div className="empty-state">
              <p>{evidence.value ? t("noSessions") : t("loadingSessions")}</p>
            </div>}
          </Section>
          <Section title={t("localDrafts")}
            action={<button type="button" disabled={!evidence.value || pending.has("draft")} onClick={() => void run("draft", msg("savingDraft"), async () => {
              await engine.createDraft();
              await evidence.refresh(true);
              return msg("draftSaved");
            })}>{t("saveDraft")}</button>}>
            <ul className="history-list">{sessions.filter(item => item.status === "draft").map(item =>
              <li key={item.id}><div><h4>{t("draft")}</h4><p className="muted">{t("createdAt", { date: date(item.createdAt) })}</p></div></li>)}</ul>
            <Feedback notice={notices.draft} />
          </Section>
        </>}
        {destination === "settings" && <>
          <Section title={t("language")}>
            <div className="settings-group">
              <div className="settings-row">
                <label htmlFor="app-language" className="field-label">{t("languagePreference")}</label>
                <select id="app-language" value={preference}
                  onChange={event => setPreference(event.target.value as LanguagePreference)}>
                  <option value="system">{t("systemDefault")}</option>
                  <option value="en" lang="en">{t("english")}</option>
                  <option value="ru" lang="ru">{t("russian")}</option>
                </select>
              </div>
            </div>
          </Section>
          <Section title={t("softwareUpdates")}>
            <div className="settings-group">
              <div className="settings-row">
                <div>
                  <p className="field-label">{t("version", { version: desktop.value?.version ?? "—" })}</p>
                  <p className="muted">{updateSupported ? t(updateChannel === "stable" ? "stableChannel" : "stagingChannel") : t("updatesUnavailable")}</p>
                </div>
                <div className="actions">
                  {update ? <>
                    <button type="button" className="primary" disabled={installBlocked || pending.has("install")}
                      onClick={askInstall}>{pending.has("install") ? t("installing") : t("installVersion", { version: update.version })}</button>
                    <button type="button" disabled={pending.has("install") || pending.has("updates")} onClick={postponeUpdate}>{t("later")}</button>
                  </> : <button type="button" className="primary" disabled={!updateSupported || pending.has("updates")}
                    onClick={checkUpdates}>{t("checkUpdates")}</button>}
                </div>
              </div>
              {update?.body && <p className="release-notes">{update.body}</p>}
            </div>
            {update && installBlocked && <p className="muted">{t("finishBeforeInstall")}</p>}
            <Feedback notice={notices.install?.message ? notices.install : notices.updates} />
          </Section>
          <Section title={t("diagnostics")}>
            <details className="diagnostics"><summary>{t("technicalDetails")}</summary>
              <dl className="source-list">
                <div><dt>{t("platform")}</dt><dd>{platform === "virtual" ? t("virtualSources") : platformNames[platform] ?? (platform || "—")}</dd></div>
                <div><dt>{t("unsyncedEvents")}</dt><dd>{desktop.value ? number(desktop.value.queuedEvents) : "—"}</dd></div>
              </dl>
              <p>{desktop.value?.capture.note}</p>
              {desktop.value?.integration.blockers.map(blocker => <p key={blocker}>{blocker}</p>)}
              {capture.value?.linux?.blockers.map(blocker => <p key={blocker}>{blocker}</p>)}
              {[...new Set([
                auth.value?.state === "error" || auth.value?.state === "unavailable" ? auth.value.message : null,
                recorder?.lastError, publisher?.state === "failed" ? publisher.message : null,
                gaze.value?.message, gaze.value?.backendAvailability.reason,
                upload?.submissionError, ...sessions.map(item => item.lastUploadError),
                ...[desktop, auth, evidence, capture, sharing, gaze, uploadRead, policyRead].map(resource => resource.error?.detail),
                ...Object.values(notices).map(notice => notice?.detail),
              ].filter((detail): detail is string => Boolean(detail)))].map(detail => <p key={detail}>{detail}</p>)}
            </details>
          </Section>
        </>}
      </div>
    </main>
    {((displayingSession && !managed) || recordingStep) && <footer className="workspace-action">
      <div className="action-context">
        {recordingStep ? <p className="muted">{t(recording ? "recordingLocally" : activePhase)}</p>
          : postCapture ? !submitted && <p className="muted" id="submit-reason">{t(evidenceReason || submissionHint)}</p>
            : <p id="start-reason" className="action-label" role="status">{t(startBlock || "readyToRecord")}</p>}
      </div>
      <div className="actions">
        {recordingStep ? <>
          {recording && <button type="button" className="danger stop-record-button" onClick={requestStop} disabled={pending.has("stop")}>
            {pending.has("stop") ? t("stoppingBusy") : t("stopRecording")}
          </button>}
          {capture.value?.linux?.state === "raw_capture_only" && <button type="button" className="danger" onClick={stopRawCapture}>{t("stopScreenCapture")}</button>}
        </> : postCapture && session ? <>
          {canResumeRecording && <button type="button" className="text-button" onClick={() => setResumeSetup(session.id)}>{t("recordAgain")}</button>}
          {submitted ? <button type="button" className="primary" onClick={() => setSignInView(true)}>{t("openAnotherSession")}</button> : <>
            {!evidenceReason && (session.pendingSegments > 0 || upload?.submissionError) &&
              <button type="button" disabled={evidenceLocked} aria-describedby="submit-reason"
                onClick={() => retryUploads(session)}>{session.pendingSegments > 0 ? t("retryUploads") : t("retrySubmission")}</button>}
            {submissionQueued ? !upload?.submissionLocked && <button type="button" className="text-button" disabled={evidenceLocked}
              onClick={() => cancelSubmission(session)}>{t("cancelQueuedSubmission")}</button>
              : <button type="button" className="primary"
                disabled={Boolean(evidenceReason) || evidenceLocked || Boolean(evidence.error)}
                aria-describedby="submit-reason" onClick={() => confirmEvidence(session, false)}>{t("submitSession")}</button>}
          </>}
        </> : <>
          <button type="button" className="text-button" disabled={Boolean(currentAuthAction)} onClick={() => setSignInView(true)}>{t("changeSession")}</button>
          <button type="button" className="primary start-record-button" aria-describedby="start-reason" disabled={Boolean(startBlock)}
            onClick={beginRecording}>{t("startRecording")}</button>
        </>}
      </div>
    </footer>}
    {confirmation && <ConfirmDialog confirmation={confirmation} dismiss={() => setConfirmation(null)} />}
    {calibrationStatus && <CalibrationDialog status={calibrationStatus} busy={pending.has("gaze")}
      error={notices.gaze?.error ? notices.gaze.message : undefined} close={closeCalibration} />}
  </div>;
}

export default App;
