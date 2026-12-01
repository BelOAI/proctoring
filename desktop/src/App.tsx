import { useCallback, useEffect, useRef, useState, type CSSProperties } from "react";
import { relaunch } from "@tauri-apps/plugin-process";
import { check, type Update } from "@tauri-apps/plugin-updater";
import { engine, type CaptureSource, type DesktopStatus, type LocalSession, type MacCaptureStatus, type LinuxAudioDevice, type LinuxCameraDevice, type LinuxAudioSelection, type LinuxCaptureStatus, type LinuxRecorderStatus, type LivePublisherStatus, type LinuxLivePublisherStatus, type MacLivePublisherStatus, type WindowsCaptureDevices, type WindowsRecordingStatus, type WindowsLivePublisherStatus, type GazeCalibrationStatus } from "./engine";

function isActiveCaptureState(state: string | undefined): boolean {
  return state === "starting" || state === "recording" || state === "stopping" || state === "recovering" || state === "raw_capture_only";
}

function App() {
  const [status, setStatus] = useState<DesktopStatus | null>(null);
  const [sessions, setSessions] = useState<LocalSession[]>([]);
  const [captureSources, setCaptureSources] = useState<CaptureSource[]>([]);
  const [captureStatus, setCaptureStatus] = useState<MacCaptureStatus | null>(null);
  const [livePublisher, setLivePublisher] = useState<LivePublisherStatus | null>(null);
  const [linuxLivePublisher, setLinuxLivePublisher] = useState<LinuxLivePublisherStatus | null>(null);
  const [macLivePublisher, setMacLivePublisher] = useState<MacLivePublisherStatus | null>(null);
  const [windowsLivePublisher, setWindowsLivePublisher] = useState<WindowsLivePublisherStatus | null>(null);
  const [liveSessionId, setLiveSessionId] = useState("");
  const [linuxCaptureStatus, setLinuxCaptureStatus] = useState<LinuxCaptureStatus | null>(null);
  const [linuxRecorderStatus, setLinuxRecorderStatus] = useState<LinuxRecorderStatus | null>(null);
  const [linuxAudioDevices, setLinuxAudioDevices] = useState<LinuxAudioDevice[]>([]);
  const [linuxCameraDevices, setLinuxCameraDevices] = useState<LinuxCameraDevice[]>([]);
  const [windowsDevices, setWindowsDevices] = useState<WindowsCaptureDevices | null>(null);
  const [windowsLiveDisplay, setWindowsLiveDisplay] = useState("");
  const [liveMicrophoneConsent, setLiveMicrophoneConsent] = useState(false);
  const [liveCameraConsent, setLiveCameraConsent] = useState(false);
  const [liveSystemAudioConsent, setLiveSystemAudioConsent] = useState(false);
  const [windowsRecording, setWindowsRecording] = useState<WindowsRecordingStatus | null>(null);
  const [gazeCalibration, setGazeCalibration] = useState<GazeCalibrationStatus | null>(null);
  const [gazeCalibrationVisible, setGazeCalibrationVisible] = useState(false);
  const [selectedLinuxMicrophone, setSelectedLinuxMicrophone] = useState("");
  const [selectedLinuxSystemAudio, setSelectedLinuxSystemAudio] = useState("");
  const [selectedLinuxCamera, setSelectedLinuxCamera] = useState("");
  const [selectedSession, setSelectedSession] = useState("");
  const [selectedDisplays, setSelectedDisplays] = useState<string[]>([]);
  const [selectedCamera, setSelectedCamera] = useState("");
  const [selectedMicrophone, setSelectedMicrophone] = useState("");
  const [captureSystemAudio, setCaptureSystemAudio] = useState(true);
  const captureSourcesLoaded = useRef(false);
  const [refreshError, setRefreshError] = useState("");
  const [deviceError, setDeviceError] = useState("");
  const [busySessionActions, setBusySessionActions] = useState<Record<string, "sync" | "finalize" | undefined>>({});
  const [message, setMessage] = useState("");
  const [updateMessage, setUpdateMessage] = useState("");
  const [updateCandidate, setUpdateCandidate] = useState<{ version: string; body: string } | null>(null);
  const [updateBusy, setUpdateBusy] = useState(false);
  const updateRef = useRef<Update | null>(null);
  const startInFlight = useRef(false);
  const installInFlight = useRef(false);
  const selectedAuthorizationSession = useRef<string | null>(null);
  const [startingCapture, setStartingCapture] = useState(false);
  const [tourId, setTourId] = useState(() => {
    const query = new URLSearchParams(window.location.search);
    return query.get("proctoring_tour_id") ?? query.get("tour_id") ?? "";
  });

  const refresh = useCallback(async () => {
    try {
      const [s, list] = await Promise.all([engine.status(), engine.sessions()]);
      setStatus(s); setSessions(list); setRefreshError("");
      if (s.authorization.state === "admitted" && s.authorization.sessionId
        && s.authorization.sessionId !== selectedAuthorizationSession.current
        && list.some((session) => session.id === s.authorization.sessionId && session.status === "admitted")) {
        setSelectedSession(s.authorization.sessionId);
        selectedAuthorizationSession.current = s.authorization.sessionId;
      }
      if (s.capture.platform === "linux") {
        setLinuxLivePublisher(await engine.linuxLivePublisherStatus());
      } else if (s.capture.platform === "windows") {
        setWindowsLivePublisher(await engine.windowsLivePublisherStatus());
      } else if (s.capture.platform === "macos") {
        setMacLivePublisher(await engine.macLivePublisherStatus());
      } else {
        setLivePublisher(await engine.livePublisherStatus());
      }
      if (s.capture.platform === "macos") {
        const [capture, gaze] = await Promise.all([engine.macCaptureStatus(), engine.macGazeCalibrationStatus()]);
        setCaptureStatus(capture);
        setGazeCalibration(gaze);
        if (!captureSourcesLoaded.current) {
          const sources = await engine.macCaptureDevices();
          captureSourcesLoaded.current = true;
          setCaptureSources(sources);
          setSelectedDisplays(sources.filter((source) => source.kind === "display").map((source) => source.id));
          setSelectedCamera(sources.find((source) => source.kind === "camera")?.id || "");
          setSelectedMicrophone(sources.find((source) => source.kind === "microphone")?.id || "");
        }
      } else if (s.capture.platform === "linux") {
        const [capture, recorder, gaze] = await Promise.all([engine.linuxCaptureStatus(), engine.linuxRecorderStatus(), engine.linuxGazeCalibrationStatus()]);
        setLinuxCaptureStatus(capture);
        setLinuxRecorderStatus(recorder);
        setGazeCalibration(gaze);
        if (!captureSourcesLoaded.current) {
          const devices = await engine.linuxAudioDevices();
          captureSourcesLoaded.current = true;
          setLinuxAudioDevices(devices);
        }
      } else if (s.capture.platform === "windows") {
        const [recording, gaze] = await Promise.all([engine.windowsRecordingStatus(), engine.windowsGazeCalibrationStatus()]);
        setWindowsRecording(recording);
        setGazeCalibration(gaze);
        if (!captureSourcesLoaded.current) {
          const devices = await engine.windowsCaptureDevices();
          setWindowsDevices(devices);
          captureSourcesLoaded.current = true;
          setSelectedDisplays(devices.displays.map((device) => device.id));
          setSelectedCamera(devices.cameras[0]?.id ?? "");
        }
      }
    } catch (error) {
      setRefreshError(`Desktop engine unavailable: ${String(error)}`);
    }
  }, []);

  useEffect(() => {
    void refresh();
    const timer = window.setInterval(() => { void refresh(); }, 3000);
    return () => window.clearInterval(timer);
  }, [refresh]);

  useEffect(() => {
    if (!gazeCalibrationVisible) return;
    const recording = status?.capture.platform === "windows"
      ? windowsRecording?.state === "recording"
      : status?.capture.platform === "macos"
        ? captureStatus?.state === "recording"
        : status?.capture.platform === "linux"
          ? linuxRecorderStatus?.state === "recording"
          : false;
    if (!recording) setGazeCalibrationVisible(false);
  }, [gazeCalibrationVisible, status?.capture.platform, windowsRecording?.state, captureStatus?.state, linuxRecorderStatus?.state]);

  useEffect(() => {
    if (gazeCalibration?.backendAvailability.available === false) setGazeCalibrationVisible(false);
  }, [gazeCalibration?.backendAvailability.available]);

  useEffect(() => () => { void updateRef.current?.close(); }, []);

  async function createDraft() {
    try {
      await engine.createDraft();
      setMessage("Local draft saved on this device. It has not been admitted by a server and cannot record or upload evidence.");
      await refresh();
    } catch (error) { setMessage(`Could not save local draft: ${String(error)}`); }
  }

  async function signIn() {
    try {
      await engine.beginAuthorization(tourId.trim());
      await refresh();
    } catch (error) {
      setMessage(String(error));
      await refresh();
    }
  }

  async function checkForUpdates() {
    if (!status || !["staging", "stable"].includes(status.updateChannel)) {
      setUpdateMessage("Updates are not configured for this build.");
      return;
    }
    setUpdateBusy(true);
    setUpdateMessage("Checking the signed update channel…");
    setUpdateCandidate(null);
    try {
      await updateRef.current?.close();
      updateRef.current = null;
      const update = await check();
      if (!update) {
        setUpdateMessage("This build is up to date.");
        return;
      }
      updateRef.current = update;
      setUpdateCandidate({ version: update.version, body: update.body ?? "" });
      setUpdateMessage(`Signed ${status.updateChannel} update available.`);
    } catch (error) {
      setUpdateMessage(`Update check failed: ${String(error)}`);
    } finally {
      setUpdateBusy(false);
    }
  }

  async function installUpdate() {
    const update = updateRef.current;
    if (!update || !status || installInFlight.current || startInFlight.current || activeRecordingSessionId) return;
    installInFlight.current = true;
    setUpdateBusy(true);
    setUpdateMessage(`Downloading signed update ${update.version}…`);
    try {
      // Recheck in the engine because displayed capture status can be stale.
      await engine.checkUpdateSafety();
      await update.downloadAndInstall((event) => {
        if (event.event === "Started") setUpdateMessage("Downloading signed update…");
        if (event.event === "Finished") setUpdateMessage("Update downloaded and verified.");
      });
      updateRef.current = null;
      setUpdateCandidate(null);
      if (status?.capture.platform !== "windows") await relaunch();
    } catch (error) {
      installInFlight.current = false;
      setUpdateMessage(`Update installation failed: ${String(error)}`);
      setUpdateBusy(false);
    }
  }

  async function dismissUpdate() {
    await updateRef.current?.close();
    updateRef.current = null;
    setUpdateCandidate(null);
    setUpdateMessage("Update postponed.");
  }

  async function syncSession(sessionId: string) {
    if (busySessionActions[sessionId]) return;
    setBusySessionActions((current) => ({ ...current, [sessionId]: "sync" }));
    try {
      const report = await engine.syncSession(sessionId);
      setMessage(`Sync finished: ${report.confirmedSegments} segments confirmed; ${report.failedSegments} uploads still need attention; ${report.acknowledgedEvents ?? 0} events acknowledged. Unconfirmed evidence remains on this device.`);
      await refresh();
    } catch (error) {
      setMessage(String(error));
    } finally {
      setBusySessionActions((current) => ({ ...current, [sessionId]: undefined }));
    }
  }

  async function startCapture() {
    if (installInFlight.current || startInFlight.current) return;
    startInFlight.current = true;
    setStartingCapture(true);
    try {
      await startPlatformCapture();
    } finally {
      startInFlight.current = false;
      setStartingCapture(false);
    }
  }

  async function startPlatformCapture() {
    if (status?.capture.platform === "windows") {
      if (!selectedSession || !selectedCamera || selectedDisplays.length === 0) {
        setMessage("Choose an admitted session, at least one display, and one camera.");
        return;
      }
      try {
        setWindowsRecording(await engine.windowsRecordingStart(selectedSession, selectedDisplays, selectedCamera, captureSystemAudio, true));
        setMessage("Windows recording started. Bounded H.264/AAC segments are being finalized into the local evidence journal.");
      } catch (error) { setMessage(`Could not start Windows recording: ${String(error)}`); }
      return;
    }
    if (status?.capture.platform === "linux") {
      if (!selectedSession || !selectedLinuxMicrophone || !selectedLinuxCamera) {
        setMessage("Choose an admitted session, microphone, and camera. Display selection is handled by the desktop permission dialog.");
        return;
      }
      try {
        const audioSources: LinuxAudioSelection[] = [{ deviceId: selectedLinuxMicrophone, role: "microphone" }];
        if (selectedLinuxSystemAudio) audioSources.push({ deviceId: selectedLinuxSystemAudio, role: "systemAudio" });
        setLinuxCaptureStatus(await engine.linuxStartRecording(selectedSession, audioSources, selectedLinuxCamera));
        setMessage("Linux capture started. Finalized MP4 segments are being imported into the local evidence journal.");
      } catch (error) { setMessage(`Could not start Linux recording: ${String(error)}`); }
      return;
    }
    if (!selectedSession || !selectedCamera || !selectedMicrophone || selectedDisplays.length === 0) {
      setMessage("Choose an admitted session, at least one display, one camera, and one microphone.");
      return;
    }
    try {
      const sourceIds = [...selectedDisplays, selectedCamera, selectedMicrophone];
      if (captureSystemAudio) sourceIds.push("systemAudio:auto");
      setCaptureStatus(await engine.macCaptureStart(selectedSession, sourceIds));
      setMessage("Native capture started. Finalized segments are being imported into the local evidence journal.");
    } catch (error) { setMessage(`Could not start recording: ${String(error)}`); }
  }

  async function stopCapture() {
    if (status?.capture.platform === "windows") {
      try {
        setWindowsRecording(await engine.windowsRecordingStop());
        setMessage("Windows capture stopped and accepted media packets drained into finalized segments.");
      } catch (error) { setMessage(`Could not stop Windows recording cleanly: ${String(error)}`); }
      return;
    }
    if (status?.capture.platform === "linux") {
      try {
        setLinuxRecorderStatus(await engine.linuxStopRecording());
        setLinuxCaptureStatus(await engine.linuxCaptureStatus());
        setMessage("Linux capture stopped. Finalized local segments remain queued for server confirmation.");
      } catch (error) { setMessage(`Could not stop Linux recording cleanly: ${String(error)}`); }
      return;
    }
    try {
      const stopped = await engine.macCaptureStop();
      setCaptureStatus(stopped);
      setMessage(stopped.lastError
        ? `Capture stopped. Local segments remain queued for server confirmation. ${stopped.lastError}`
        : "Capture stopped. Local segments remain queued for server confirmation.");
    } catch (error) { setMessage(`Could not stop recording cleanly: ${String(error)}`); }
  }

  async function stopLinuxRawCapture() {
    try {
      setLinuxCaptureStatus(await engine.linuxEndRawCapture());
      setMessage("Linux live capture stopped. No evidence recording or manifest was created.");
    } catch (error) { setMessage(`Could not stop Linux live capture: ${String(error)}`); }
  }

  async function startGazeCalibration() {
    const platform = status?.capture.platform;
    const active = platform === "windows"
      ? { sessionId: windowsRecording?.sessionId, recording: windowsRecording?.state === "recording" }
      : platform === "macos"
        ? { sessionId: captureStatus?.sessionId, recording: captureStatus?.state === "recording" }
        : platform === "linux"
          ? { sessionId: linuxRecorderStatus?.sessionId, recording: linuxRecorderStatus?.state === "recording" }
          : { sessionId: null, recording: false };
    if (!active.sessionId || !active.recording || !platform) return;
    const displayId = platform === "linux"
      ? linuxCaptureStatus?.displayStreams[0]?.sourceId
      : selectedDisplays[0];
    if (!gazeCalibration?.backendAvailability.available) {
      setMessage(`Could not start gaze calibration: ${gazeCalibration?.backendAvailability.reason ?? "gaze backend availability has not been confirmed"}`);
      return;
    }
    if (!displayId) { setMessage("Select a display before calibrating gaze."); return; }
    try {
      const calibration = platform === "windows"
        ? await engine.windowsGazeCalibrationStart(active.sessionId, displayId)
        : platform === "macos"
          ? await engine.macGazeCalibrationStart(active.sessionId, displayId)
          : await engine.linuxGazeCalibrationStart(active.sessionId, displayId);
      setGazeCalibration(calibration);
      setGazeCalibrationVisible(true);
      setMessage(`Gaze calibration started on ${displayId}.`);
    } catch (error) { setMessage(`Could not start gaze calibration: ${String(error)}`); }
  }

  async function cancelGazeCalibration() {
    try {
      const calibration = status?.capture.platform === "macos"
        ? await engine.macGazeCalibrationCancel()
        : status?.capture.platform === "linux"
          ? await engine.linuxGazeCalibrationCancel()
          : await engine.windowsGazeCalibrationCancel();
      setGazeCalibration(calibration);
      setGazeCalibrationVisible(false);
    } catch (error) { setMessage(`Could not cancel gaze calibration: ${String(error)}`); }
  }

  async function closeGazeCalibration() {
    try {
      const calibration = status?.capture.platform === "macos"
        ? await engine.macGazeCalibrationClose()
        : status?.capture.platform === "linux"
          ? await engine.linuxGazeCalibrationClose()
          : await engine.windowsGazeCalibrationClose();
      setGazeCalibration(calibration);
      setGazeCalibrationVisible(false);
    } catch (error) { setMessage(`Could not close gaze calibration: ${String(error)}`); }
  }

  function gazeControls(isRecording: boolean) {
    if (!isRecording) return null;
    const gazeAvailable = gazeCalibration?.backendAvailability.available === true;
    const gazeUnavailableMessage = gazeCalibration
      ? `Gaze analysis unavailable: ${gazeCalibration.backendAvailability.reason ?? "native backend is not configured"}.`
      : "Checking gaze analysis availability; calibration is disabled until the backend is confirmed.";
    const hasDisplay = status?.capture.platform === "linux"
      ? Boolean(linuxCaptureStatus?.displayStreams.length)
      : selectedDisplays.length > 0;
    return <div className="capture-controls">
      <div className="eyebrow">GAZE ANALYSIS · {gazeCalibration?.state ?? "uncalibrated"}</div>
      <div className="small-note">{gazeAvailable
        ? gazeCalibration?.message ?? "Screen coordinates stay unavailable until this session and display are calibrated."
        : gazeUnavailableMessage}</div>
      {gazeAvailable && gazeCalibration?.calibrationId
        ? <div className="small-note">Saved calibration {gazeCalibration.calibrationId} · {gazeCalibration.displayId}</div>
        : gazeAvailable
          ? <button className="quiet" disabled={!hasDisplay || gazeCalibrationVisible} onClick={() => void startGazeCalibration()}>Calibrate gaze on a selected display</button>
          : null}
    </div>;
  }

  async function finalizeSession(sessionId: string) {
    if (!sessionId) return;
    if (busySessionActions[sessionId]) return;
    setBusySessionActions((current) => ({ ...current, [sessionId]: "finalize" }));
    try {
      const report = await engine.finalizeSession(sessionId);
      setMessage(`Session finalized: ${report.manifest.object_count} objects; capture ${report.manifest.capture_status}, storage ${report.manifest.storage_status}, media validation ${report.manifest.media_validation_status}, review ${report.manifest.review_status}. ${report.cleanedSegments} local files cleaned after the server receipt.`);
      await refresh();
    } catch (error) { setMessage(`Could not finalize session: ${String(error)}`); }
    finally { setBusySessionActions((current) => ({ ...current, [sessionId]: undefined })); }
  }

  async function refreshDevices() {
    if (!status) return;
    try {
      if (status.capture.platform === "macos") {
        const sources = await engine.macCaptureDevices();
        setCaptureSources(sources);
        const availableDisplays = new Set(sources.filter((source) => source.kind === "display").map((source) => source.id));
        setSelectedDisplays((current) => {
          const stillAvailable = current.filter((id) => availableDisplays.has(id));
          return stillAvailable.length > 0 ? stillAvailable : [...availableDisplays];
        });
        const cameras = sources.filter((source) => source.kind === "camera");
        const microphones = sources.filter((source) => source.kind === "microphone");
        setSelectedCamera((current) => cameras.some((source) => source.id === current) ? current : cameras[0]?.id ?? "");
        setSelectedMicrophone((current) => microphones.some((source) => source.id === current) ? current : microphones[0]?.id ?? "");
      } else if (status.capture.platform === "linux") {
        const [devices, cameras] = await Promise.all([engine.linuxAudioDevices(), engine.linuxCameraDevices()]);
        setLinuxAudioDevices(devices);
        setLinuxCameraDevices(cameras);
        setSelectedLinuxCamera((current) => cameras.some((camera) => camera.id === current) ? current : cameras[0]?.id ?? "");
        setSelectedLinuxMicrophone((current) => devices.some((device) => device.id === current) ? current : "");
        setSelectedLinuxSystemAudio((current) => devices.some((device) => device.id === current) ? current : "");
      } else if (status.capture.platform === "windows") {
        const devices = await engine.windowsCaptureDevices();
        setWindowsDevices(devices);
        const availableDisplays = new Set(devices.displays.map((device) => device.id));
        setSelectedDisplays((current) => {
          const stillAvailable = current.filter((id) => availableDisplays.has(id));
          return stillAvailable.length > 0 ? stillAvailable.slice(0, 4) : devices.displays.slice(0, 4).map((device) => device.id);
        });
        setSelectedCamera((current) => devices.cameras.some((device) => device.id === current) ? current : devices.cameras[0]?.id ?? "");
      }
      setMessage("Capture devices refreshed. Existing selections were kept where the devices are still available.");
      setDeviceError("");
    } catch (error) {
      setDeviceError(`Could not refresh capture devices: ${String(error)}`);
    }
  }

  const activeRecordingSessionId = status?.capture.platform === "windows"
    ? windowsRecording && isActiveCaptureState(windowsRecording.state) ? windowsRecording.sessionId : null
    : status?.capture.platform === "linux"
      ? linuxRecorderStatus && isActiveCaptureState(linuxRecorderStatus.state) ? linuxRecorderStatus.sessionId : null
      : status?.capture.platform === "macos"
        ? captureStatus && isActiveCaptureState(captureStatus.state) ? captureStatus.sessionId : null
        : null;
  const linuxEvidenceCaptureActive = isActiveCaptureState(linuxRecorderStatus?.state);
  const linuxRawCaptureActive = linuxCaptureStatus?.state === "raw_capture_only";
  const linuxCaptureStarting = linuxCaptureStatus?.state === "starting";
  const captureBackendState = !status
    ? "CHECKING"
    : activeRecordingSessionId
      ? "RECORDING"
      : status.capture.platform === "linux"
        ? linuxCaptureStatus?.recordingReady ? "READY" : "PERMISSION"
        : status.capture.state === "available" ? "READY"
          : status.capture.state === "permission_required" ? "PERMISSION"
            : status.capture.state === "unavailable" ? "UNAVAILABLE" : "NOT CONNECTED";
  const pendingEvidenceUploads = status?.pendingEvidenceUploads ?? 0;
  const confirmedEvidenceUploads = status?.confirmedEvidenceUploads ?? 0;

  async function startLivePublisher() {
    try {
      if (status?.capture.platform === "linux") {
        setLinuxLivePublisher(await engine.linuxLivePublisherStart(liveSessionId, liveMicrophoneConsent, liveCameraConsent, liveSystemAudioConsent));
        setMessage(liveMicrophoneConsent || liveCameraConsent || liveSystemAudioConsent
          ? "LiveKit display and your selected, consented media tracks are starting."
          : "LiveKit display publishing started. Camera and microphone are not sent.");
      } else if (status?.capture.platform === "windows") {
        setWindowsLivePublisher(await engine.windowsLivePublisherStart(liveSessionId, windowsLiveDisplay, liveMicrophoneConsent, liveCameraConsent, liveSystemAudioConsent));
        setMessage(liveCameraConsent || liveMicrophoneConsent || liveSystemAudioConsent
          ? "LiveKit display and your selected, consented media tracks are starting."
          : "LiveKit display publishing started. Camera and microphone are not sent.");
      } else if (status?.capture.platform === "macos") {
        setMacLivePublisher(await engine.macLivePublisherStart(liveSessionId, liveMicrophoneConsent, liveCameraConsent, liveSystemAudioConsent));
        setMessage(liveMicrophoneConsent || liveCameraConsent || liveSystemAudioConsent
          ? "LiveKit display and your selected, consented media tracks are starting."
          : "LiveKit display publishing started. Camera and microphone are not sent.");
      } else {
        setLivePublisher(await engine.livePublisherStart(liveSessionId));
        setMessage("Publisher lease acquired. Native LiveKit media is unavailable on this platform; no audio or video is sent.");
      }
    } catch (error) { setMessage(`Could not acquire publisher lease: ${String(error)}`); }
  }

  async function renewLivePublisher() {
    try {
      setLivePublisher(await engine.livePublisherRenew());
      setMessage("Publisher lease renewed. Native media transport remains unavailable; no media is being sent.");
    } catch (error) { setMessage(`Could not renew publisher lease: ${String(error)}`); }
  }

  async function stopLivePublisher() {
    try {
      if (status?.capture.platform === "linux") {
        setLinuxLivePublisher(await engine.linuxLivePublisherStop());
      } else if (status?.capture.platform === "windows") {
        setWindowsLivePublisher(await engine.windowsLivePublisherStop());
      } else if (status?.capture.platform === "macos") {
        setMacLivePublisher(await engine.macLivePublisherStop());
      } else {
        setLivePublisher(await engine.livePublisherStop());
      }
      setMessage("Live publisher stopped and its lease released.");
    } catch (error) { setMessage(`Could not release publisher lease: ${String(error)}`); }
  }

  return <main className="shell">
    {gazeCalibrationVisible && gazeCalibration && <section className="gaze-calibration" aria-live="polite">
      <div className="gaze-calibration-copy" style={calibrationCopyStyle(gazeCalibration.nextTarget)}>
        <div className="eyebrow">SESSION GAZE CALIBRATION</div>
        <h2>{gazeCalibration.state === "calibrated" ? "Calibration saved" : gazeCalibration.state === "calibrating" ? "Look at the target" : "Calibration unavailable"}</h2>
        <p>{gazeCalibration.message ?? "Keep your head still and look at each target."}</p>
        <p className="small-note">Display {gazeCalibration.displayId ?? "—"} · {gazeCalibration.completedTargets}/{gazeCalibration.totalTargets} targets · target samples {currentTargetSamples(gazeCalibration)}/{gazeCalibration.requiredSamplesPerTarget}</p>
        {gazeCalibration.state === "calibrated" ? <button className="primary" onClick={() => void closeGazeCalibration()}>Continue recording</button> : <button className="quiet" onClick={() => void cancelGazeCalibration()}>Cancel calibration</button>}
      </div>
      {gazeCalibration.state === "calibrating" && gazeCalibration.nextTarget && <div className="gaze-target" style={calibrationTargetStyle(gazeCalibration.nextTarget)} aria-label={`Look at ${gazeCalibration.nextTarget.replaceAll("_", " ")}`} />}
    </section>}
    <header className="topbar">
      <div className="brand-mark">P</div>
      <div><div className="eyebrow">DESKTOP TOOLKIT</div><h1>Proctoring</h1></div>
      <div className="version">ENGINE {status?.version ?? "…"}</div>
    </header>

    <div className="update-bar">
      <div className="update-copy">
        <div className="eyebrow">SIGNED UPDATES · {(status?.updateChannel ?? "checking").toUpperCase()}</div>
        <div className="update-message">{updateCandidate ? `Version ${updateCandidate.version} is ready.` : updateMessage || "Updates are checked only when you ask."}</div>
        {updateCandidate?.body && <div className="update-notes">{updateCandidate.body}</div>}
      </div>
      <div className="button-row">
        {updateCandidate ? <>
          <button className="primary" disabled={updateBusy || startingCapture || Boolean(activeRecordingSessionId)} onClick={() => void installUpdate()}>{updateBusy ? "Updating…" : `Install ${updateCandidate.version}`}</button>
          <button className="quiet" disabled={updateBusy} onClick={() => void dismissUpdate()}>Later</button>
        </> : <button className="quiet" disabled={updateBusy || !["staging", "stable"].includes(status?.updateChannel ?? "")} onClick={() => void checkForUpdates()}>{updateBusy ? "Checking…" : "Check for updates"}</button>}
      </div>
    </div>

    <section className="hero">
      <div className="hero-copy">
        <div className="eyebrow">PARTICIPANT WORKSPACE</div>
        <h2>Evidence, captured<br />with care.</h2>
        <p>Local recovery metadata stays on this device. Recording requires an admitted session and the native capture backend for this platform.</p>
        <label className="authorization-context">BeloAI tour ID
          <input value={tourId} onChange={(event) => setTourId(event.target.value)} placeholder="Provided by the eligible contest" autoComplete="off" spellCheck={false} />
        </label>
        <div className="small-note">The ID selects an authorization request. BeloAI checks eligibility and supplies the signed entitlement.</div>
        <button className="primary" onClick={signIn} disabled={status?.integration.state !== "configured" || status?.authorization.state === "authorizing" || status?.authorization.state === "processing"}>
          <span>↗</span> {status?.authorization.state === "authorizing" ? "Continue in browser" : "Sign in to proctoring"}
        </button>
        <div className="small-note">{status?.authorization.message ?? "Checking sign-in status…"}</div>
        {status?.capture.platform === "windows" ? <div className="capture-controls">
          <div className="eyebrow">WINDOWS NATIVE RECORDING · {windowsRecording?.state ?? "checking"}</div>
          <button className="quiet device-refresh" onClick={() => void refreshDevices()} disabled={Boolean(windowsRecording && ["starting", "recording", "stopping"].includes(windowsRecording.state))}>Refresh devices ↻</button>
          <label>Admitted session<select value={selectedSession} onChange={(event) => setSelectedSession(event.target.value)}>
            <option value="">Choose a session</option>{sessions.filter((item) => item.status === "admitted").map((item) => <option key={item.id} value={item.id}>{item.id}</option>)}
          </select></label>
          <fieldset><legend>Displays (up to four)</legend>{windowsDevices?.displays.map((display) => <label className="check-option" key={display.id}><input type="checkbox" checked={selectedDisplays.includes(display.id)} disabled={!selectedDisplays.includes(display.id) && selectedDisplays.length >= 4} onChange={(event) => setSelectedDisplays((current) => event.target.checked ? [...current, display.id] : current.filter((id) => id !== display.id))} />{display.width}×{display.height} · {display.id}</label>)}</fieldset>
          <label>Camera<select value={selectedCamera} onChange={(event) => setSelectedCamera(event.target.value)}><option value="">Choose a camera</option>{windowsDevices?.cameras.map((camera) => <option key={camera.id} value={camera.id}>{camera.label}</option>)}</select></label>
          <label className="check-option"><input type="checkbox" checked={captureSystemAudio} onChange={(event) => setCaptureSystemAudio(event.target.checked)} />Capture system audio</label>
          {windowsRecording?.lastError && <div className="small-note">Capture issue: {windowsRecording.lastError}</div>}
          <div className="small-note">Finalized {windowsRecording?.finalizedSegments ?? 0} segments · {windowsRecording?.coverageRecords ?? 0} coverage records · {windowsRecording?.droppedPackets ?? 0} dropped packets</div>
          {windowsRecording?.state === "recording" && <div className="capture-controls">
            {gazeControls(windowsRecording.state === "recording")}
          </div>}
          {isActiveCaptureState(windowsRecording?.state) ? <button className="primary" onClick={() => void stopCapture()}>Stop recording</button> : <button className="primary" disabled={updateBusy || startingCapture || status?.authorization.state !== "admitted" || !selectedSession || !selectedCamera || selectedDisplays.length === 0} onClick={() => void startCapture()}>Start recording</button>}
          <div className="small-note">Camera and microphone are required. Windows package and device/restart recovery qualification remain pending.</div>
        </div> : status?.capture.platform === "macos" ? <div className="capture-controls">
          <div className="eyebrow">MACOS NATIVE CAPTURE · {captureStatus?.state ?? "checking"}</div>
          <button className="quiet device-refresh" onClick={() => void refreshDevices()} disabled={Boolean(captureStatus && ["starting", "recording", "stopping", "recovering"].includes(captureStatus.state))}>Refresh devices ↻</button>
          <label>Admitted session<select value={selectedSession} onChange={(event) => setSelectedSession(event.target.value)}>
            <option value="">Choose a session</option>{sessions.filter((item) => item.status === "admitted").map((item) => <option key={item.id} value={item.id}>{item.id}</option>)}
          </select></label>
          <fieldset><legend>Displays</legend>{captureSources.filter((source) => source.kind === "display").map((source) => <label className="check-option" key={source.id}><input type="checkbox" checked={selectedDisplays.includes(source.id)} onChange={(event) => setSelectedDisplays((current) => event.target.checked ? [...current, source.id] : current.filter((id) => id !== source.id))} />{source.label}</label>)}</fieldset>
          <label>Camera<select value={selectedCamera} onChange={(event) => setSelectedCamera(event.target.value)}><option value="">Choose a camera</option>{captureSources.filter((source) => source.kind === "camera").map((source) => <option key={source.id} value={source.id}>{source.label}</option>)}</select></label>
          <label>Microphone<select value={selectedMicrophone} onChange={(event) => setSelectedMicrophone(event.target.value)}><option value="">Choose a microphone</option>{captureSources.filter((source) => source.kind === "microphone").map((source) => <option key={source.id} value={source.id}>{source.label}</option>)}</select></label>
          <label className="check-option"><input type="checkbox" checked={captureSystemAudio} onChange={(event) => setCaptureSystemAudio(event.target.checked)} />Capture system audio</label>
          {captureStatus?.lastError && <div className="small-note">Capture issue: {captureStatus.lastError}</div>}
          <div className="small-note">Imported {captureStatus?.importedSegments ?? 0} segments · {captureStatus?.coverageRecords ?? 0} coverage records</div>
          {gazeControls(captureStatus?.state === "recording")}
          {isActiveCaptureState(captureStatus?.state) ? <button className="primary" onClick={() => void stopCapture()}>Stop recording</button> : <button className="primary" disabled={updateBusy || startingCapture || status?.authorization.state !== "admitted" || !selectedSession || !selectedCamera || !selectedMicrophone || selectedDisplays.length === 0} onClick={() => void startCapture()}>Start recording</button>}
          <div className="small-note">Capture is connected on macOS only; physical-device, restart, and signed-package qualification is pending.</div>
        </div> : status?.capture.platform === "linux" ? <div className="capture-controls">
          <div className="eyebrow">LINUX NATIVE CAPTURE · {linuxCaptureStatus?.state ?? "checking"}</div>
          <button className="quiet device-refresh" onClick={() => void refreshDevices()} disabled={linuxRecorderStatus?.state === "recording"}>Refresh devices and request camera access ↻</button>
          <label>Admitted session<select value={selectedSession} onChange={(event) => setSelectedSession(event.target.value)}>
            <option value="">Choose a session</option>{sessions.filter((item) => item.status === "admitted").map((item) => <option key={item.id} value={item.id}>{item.id}</option>)}
          </select></label>
          <label>Microphone<select value={selectedLinuxMicrophone} onChange={(event) => setSelectedLinuxMicrophone(event.target.value)}><option value="">Choose a microphone</option>{linuxAudioDevices.map((device) => <option key={device.id} value={device.id}>{device.label}</option>)}</select></label>
          <label>Camera<select value={selectedLinuxCamera} onChange={(event) => setSelectedLinuxCamera(event.target.value)}><option value="">Choose a camera</option>{linuxCameraDevices.map((device) => <option key={device.id} value={device.id}>{device.label}</option>)}</select></label>
          <label>System audio monitor (optional)<select value={selectedLinuxSystemAudio} onChange={(event) => setSelectedLinuxSystemAudio(event.target.value)}><option value="">Do not capture system audio</option>{linuxAudioDevices.filter((device) => device.id !== selectedLinuxMicrophone).map((device) => <option key={device.id} value={device.id}>{device.label}</option>)}</select></label>
          <div className="small-note">Camera devices are listed only after consent through the desktop camera portal. Display capture uses the desktop display permission dialog.</div>
          {linuxRecorderStatus?.lastError && <div className="small-note">Capture issue: {linuxRecorderStatus.lastError}</div>}
          <div className="small-note">Finalized {linuxRecorderStatus?.finalizedSegments ?? 0} segments · {linuxRecorderStatus?.coverageRecords ?? 0} coverage records · {linuxRecorderStatus?.muxer ?? "checking encoder"}</div>
          {linuxEvidenceCaptureActive ? <button className="primary" onClick={() => void stopCapture()}>Stop recording</button> : linuxRawCaptureActive ? <button className="primary" onClick={() => void stopLinuxRawCapture()}>Stop live capture</button> : <button className="primary" disabled={updateBusy || startingCapture || linuxCaptureStarting || status?.authorization.state !== "admitted" || !selectedSession || !selectedLinuxMicrophone || !selectedLinuxCamera} onClick={() => void startCapture()}>{linuxCaptureStarting ? "Capture permission pending" : "Start recording"}</button>}
          {linuxCaptureStatus?.blockers.map((blocker) => <div className="small-note" key={blocker}>{blocker}</div>)}
          {gazeControls(linuxRecorderStatus?.state === "recording")}
        </div> : <button className="quiet" disabled><span>◷</span> Recording unavailable · platform capture integration incomplete</button>}
        <button className="quiet" onClick={createDraft}>Save a local draft</button>
        <div className="small-note">Drafts stay on this device and are not server sessions.</div>
      </div>
      <div className="status-card">
        <div className="card-head"><span className="eyebrow">SYSTEM STATUS</span><span className="state-pill"><i /> FOUNDATION</span></div>
        <div className="status-line"><span className="status-icon good">✓</span><div><b>Local recovery journal</b><small>SQLite WAL · persistent on this device</small></div><strong>READY</strong></div>
        <div className="status-line"><span className={`status-icon ${["READY", "RECORDING"].includes(captureBackendState) ? "good" : "pending"}`}>{["READY", "RECORDING"].includes(captureBackendState) ? "✓" : "◷"}</span><div><b>Capture backend</b><small>{status?.capture.note ?? "Checking native capabilities…"}</small></div><strong>{captureBackendState}</strong></div>
        <div className="status-line"><span className={`status-icon ${pendingEvidenceUploads > 0 ? "pending" : "good"}`}>{pendingEvidenceUploads > 0 ? "◷" : "✓"}</span><div><b>Evidence uploads</b><small>{confirmedEvidenceUploads} server-confirmed · {pendingEvidenceUploads} awaiting confirmation</small></div><strong>{pendingEvidenceUploads > 0 ? "QUEUED" : "CURRENT"}</strong></div>
        <div className="status-line"><span className={`status-icon ${status?.integration.state === "ready" ? "good" : "pending"}`}>{status?.integration.state === "ready" ? "✓" : "◷"}</span><div><b>Server admission</b><small>{status?.integration.state === "ready" ? "Host integration is configured and a session is admitted." : status?.integration.blockers[0] ?? status?.authorization.message ?? "Checking host integration…"}</small></div><strong>{status?.integration.state === "ready" ? "READY" : status?.integration.state === "configured" ? "CONFIGURED" : "NOT CONFIGURED"}</strong></div>
        {status?.integration.blockers.map((blocker) => <div className="small-note" key={blocker}>{blocker}</div>)}
        <div className="status-footer"><span>PLATFORM</span><b>{status?.capture.platform ?? "—"}</b><span>UNSYNCED EVENTS</span><b>{status?.queuedEvents ?? "—"}</b></div>
      </div>
    </section>

    <section className="sessions">
      <div className="section-title"><div><div className="eyebrow">ON THIS DEVICE</div><h3>Local sessions</h3></div><button className="quiet" onClick={() => void refresh()}>Refresh ↻</button></div>
      {refreshError && <div className="notice error" role="alert">{refreshError}</div>}
      {deviceError && <div className="notice error" role="alert">{deviceError}</div>}
      {message && <div className="notice" role="status">{message}</div>}
      {sessions.length === 0 ? <div className="empty"><div className="empty-mark">◌</div><b>No local sessions yet</b><span>Sessions and recovery state will appear here.</span></div> :
        <div className="session-list">{sessions.map(item => {
          const busy = busySessionActions[item.id];
          const canSync = item.status === "admitted" || item.status === "recording" || item.status === "uploading";
          const canFinalize = item.status === "admitted" || item.status === "recording" || item.status === "uploading";
          const isCapturing = activeRecordingSessionId === item.id;
          const uploadsPending = item.pendingSegments > 0;
          return <article className="session-row" key={item.id}>
            <div className="session-dot" />
            <div className="session-info"><b>{item.status === "draft" ? "Local draft" : item.status}</b><small>{item.id}</small><small>Recording deadline {item.recordingDeadline ? new Date(item.recordingDeadline * 1000).toLocaleString() : "not set"} · upload deadline {item.uploadDeadline ? new Date(item.uploadDeadline * 1000).toLocaleString() : "not set"}</small>
            {item.status !== "draft" && <small>
              {item.confirmedSegments} server-confirmed uploads · {item.pendingSegments} awaiting upload confirmation
              {item.waitingRetrySegments > 0 && ` · ${item.waitingRetrySegments} waiting to retry`}
              {item.interruptedSegments > 0 && ` · ${item.interruptedSegments} interrupted and kept on this device`}
            </small>}
            {item.lastUploadError && <small className="upload-error">Last upload issue: {item.lastUploadError}</small>}
            </div>
            <span className="tag">{item.status === "admitted" ? "ADMITTED" : item.status === "completed" ? "COMPLETED" : "LOCAL"}</span>
            {canSync && <button className="quiet" disabled={Boolean(busy)} onClick={() => void syncSession(item.id)}>{busy === "sync" ? "Syncing…" : "Sync evidence"}</button>}
            {canFinalize && <button className="quiet" disabled={Boolean(busy) || isCapturing || uploadsPending} title={isCapturing ? "Stop recording before finalizing" : uploadsPending ? "Sync evidence and wait for server upload confirmation before finalizing" : "Submit the manifest after all uploads are confirmed"} onClick={() => void finalizeSession(item.id)}>{isCapturing ? "Stop to finalize" : uploadsPending ? "Awaiting upload confirmation" : busy === "finalize" ? "Finalizing…" : "Finalize session"}</button>}
            {item.status === "completed" && <button className="quiet" disabled={Boolean(busy)} onClick={() => void finalizeSession(item.id)}>{busy === "finalize" ? "Checking receipt…" : "Retry local cleanup"}</button>}
          </article>;
        })}</div>}
    </section>
    <section className="sessions live-publisher">
      {status?.capture.platform === "linux" ? <>
      <div className="section-title"><div><div className="eyebrow">LIVE VIEW</div><h3>Linux display publisher</h3></div><span className="tag">{linuxLivePublisher?.state.toUpperCase() ?? "CHECKING"}</span></div>
      <p className="small-note">Publishes the selected display while a reviewer lease is active. Camera, microphone, and selected system-audio tracks are independently opt-in and require host policy plus session-bound consent.</p>
      {linuxLivePublisher?.leaseId && linuxLivePublisher.state !== "idle" ? <div className="capture-controls">
        <div className="small-note">Lease {linuxLivePublisher.leaseId} · room {linuxLivePublisher.room ?? "—"} · expires {linuxLivePublisher.expiresAt ? new Date(linuxLivePublisher.expiresAt * 1000).toLocaleTimeString() : "—"}</div>
        <div className="small-note">{linuxLivePublisher.message}</div>
        <div className="small-note">Frames published {linuxLivePublisher.publishedFrames} · dropped {linuxLivePublisher.droppedFrames}</div>
        <div className="small-note">Microphone frames published {linuxLivePublisher.publishedAudioFrames} · dropped chunks {linuxLivePublisher.droppedAudioChunks}</div>
        <div className="small-note">Camera frames published {linuxLivePublisher.publishedCameraFrames} · dropped {linuxLivePublisher.droppedCameraFrames}</div>
        <div className="small-note">System audio frames published {linuxLivePublisher.publishedSystemAudioFrames} · dropped chunks {linuxLivePublisher.droppedSystemAudioChunks}</div>
        <button className="quiet" onClick={() => void stopLivePublisher()}>Stop live display</button>
      </div> : <div className="capture-controls">
        <label>Recording session<select value={liveSessionId} onChange={(event) => { setLiveSessionId(event.target.value); setLiveMicrophoneConsent(false); setLiveCameraConsent(false); setLiveSystemAudioConsent(false); }}>
          <option value="">Choose the active recording</option>{sessions.filter((item) => item.status === "recording" || linuxRecorderStatus?.state === "recording" && item.id === linuxRecorderStatus.sessionId).map((item) => <option key={item.id} value={item.id}>{item.id}</option>)}
        </select></label>
        <label className="checkbox-row"><input type="checkbox" checked={liveMicrophoneConsent} onChange={(event) => setLiveMicrophoneConsent(event.target.checked)} />I consent to sending my captured microphone audio to active live reviewers for this session.</label>
        <label className="checkbox-row"><input type="checkbox" checked={liveCameraConsent} onChange={(event) => setLiveCameraConsent(event.target.checked)} />I consent to sending video from my selected camera to active live reviewers for this session.</label>
        {linuxCaptureStatus?.activeAudio.some((source) => source.role === "systemAudio") && <label className="checkbox-row"><input type="checkbox" checked={liveSystemAudioConsent} onChange={(event) => setLiveSystemAudioConsent(event.target.checked)} />I consent to sending recorded system audio to active live reviewers for this session.</label>}
        <div className="small-note">Each selected source requires host policy and session-bound consent. System audio can be published only when selected for recording.</div>
        <button className="primary" disabled={!liveSessionId || linuxCaptureStatus?.state !== "recording"} onClick={() => void startLivePublisher()}>Start display live view</button>
      </div>}
      </> : status?.capture.platform === "macos" ? <>
      <div className="section-title"><div><div className="eyebrow">LIVE VIEW</div><h3>macOS display publisher</h3></div><span className="tag">{macLivePublisher?.state.toUpperCase() ?? "CHECKING"}</span></div>
      <p className="small-note">Publishes the selected display while a reviewer lease is active. Camera, microphone, and system-audio tracks are independently opt-in and require host policy plus session-bound consent.</p>
      {macLivePublisher?.state === "starting" ? <div className="capture-controls">
        <div className="small-note">Publisher setup is pending. You can cancel it before a lease or media track is installed.</div>
        <button className="quiet" onClick={() => void stopLivePublisher()}>Cancel publisher start</button>
      </div> : macLivePublisher?.leaseId && macLivePublisher.state !== "idle" ? <div className="capture-controls">
        <div className="small-note">Lease {macLivePublisher.leaseId} · room {macLivePublisher.room ?? "—"} · expires {macLivePublisher.expiresAt ? new Date(macLivePublisher.expiresAt * 1000).toLocaleTimeString() : "—"}</div>
        <div className="small-note">{macLivePublisher.message}</div>
        <div className="small-note">Frames published {macLivePublisher.publishedFrames} · dropped {macLivePublisher.droppedFrames}</div>
        <div className="small-note">Microphone frames published {macLivePublisher.publishedAudioFrames} · dropped chunks {macLivePublisher.droppedAudioChunks}</div>
        <div className="small-note">Camera frames published {macLivePublisher.publishedCameraFrames} · dropped {macLivePublisher.droppedCameraFrames}</div>
        <div className="small-note">System audio frames published {macLivePublisher.publishedSystemAudioFrames} · dropped chunks {macLivePublisher.droppedSystemAudioChunks}</div>
        <button className="quiet" onClick={() => void stopLivePublisher()}>Stop live display</button>
      </div> : <div className="capture-controls">
        <label>Active recording<select value={liveSessionId} onChange={(event) => { setLiveSessionId(event.target.value); setLiveMicrophoneConsent(false); setLiveCameraConsent(false); setLiveSystemAudioConsent(false); }}>
          <option value="">Choose the active recording</option>{captureStatus?.sessionId && captureStatus.state === "recording" && <option value={captureStatus.sessionId}>{captureStatus.sessionId}</option>}
        </select></label>
        <label className="checkbox-row"><input type="checkbox" checked={liveMicrophoneConsent} onChange={(event) => setLiveMicrophoneConsent(event.target.checked)} />I consent to sending my captured microphone audio to active live reviewers for this session.</label>
        <label className="checkbox-row"><input type="checkbox" checked={liveCameraConsent} onChange={(event) => setLiveCameraConsent(event.target.checked)} />I consent to sending video from my selected camera to active live reviewers for this session.</label>
        <label className="checkbox-row"><input type="checkbox" checked={liveSystemAudioConsent} onChange={(event) => setLiveSystemAudioConsent(event.target.checked)} />I consent to sending system audio from the selected display to active live reviewers for this session.</label>
        <div className="small-note">Each selected source requires host policy and session-bound consent. The system-audio mix includes audio from the proctoring app itself.</div>
        <button className="primary" disabled={!liveSessionId || captureStatus?.state !== "recording" || captureStatus.sessionId !== liveSessionId} onClick={() => void startLivePublisher()}>Start display live view</button>
      </div>}
      </> : status?.capture.platform === "windows" ? <>
      <div className="section-title"><div><div className="eyebrow">LIVE VIEW</div><h3>Windows display publisher</h3></div><span className="tag">{windowsLivePublisher?.state.toUpperCase() ?? "CHECKING"}</span></div>
      <p className="small-note">Publishes the selected display while a reviewer lease is active. Camera, microphone, and selected system-audio tracks are independently opt-in and require host policy plus session-bound consent.</p>
      {windowsLivePublisher?.state === "starting" ? <div className="capture-controls">
        <div className="small-note">Publisher setup is pending. Cancel to release the lease and detach the bounded frame tap.</div>
        <button className="quiet" onClick={() => void stopLivePublisher()}>Cancel publisher start</button>
      </div> : windowsLivePublisher?.leaseId && (windowsLivePublisher.state !== "idle" || windowsLivePublisher.leaseRelease === "expiry_fallback") ? <div className="capture-controls">
        <div className="small-note">Lease {windowsLivePublisher.leaseId} · room {windowsLivePublisher.room ?? "—"} · expires {windowsLivePublisher.expiresAt ? new Date(windowsLivePublisher.expiresAt * 1000).toLocaleTimeString() : "—"}</div>
        <div className="small-note">{windowsLivePublisher.message}</div>
        {windowsLivePublisher.leaseRelease === "expiry_fallback" && <div className="small-note">Server release was not confirmed; access ends when the lease expires.</div>}
        <div className="small-note">Frames published {windowsLivePublisher.publishedFrames} · dropped {windowsLivePublisher.droppedFrames}</div>
        <div className="small-note">Microphone frames published {windowsLivePublisher.publishedAudioFrames} · dropped chunks {windowsLivePublisher.droppedAudioChunks}</div>
        <div className="small-note">Camera frames published {windowsLivePublisher.publishedCameraFrames} · dropped {windowsLivePublisher.droppedCameraFrames}</div>
        <div className="small-note">System audio frames published {windowsLivePublisher.publishedSystemAudioFrames} · dropped chunks {windowsLivePublisher.droppedSystemAudioChunks}</div>
        <button className="quiet" onClick={() => void stopLivePublisher()}>Stop live display</button>
      </div> : <div className="capture-controls">
        <label>Active recording<select value={liveSessionId} onChange={(event) => { setLiveSessionId(event.target.value); setLiveMicrophoneConsent(false); setLiveCameraConsent(false); setLiveSystemAudioConsent(false); }}>
          <option value="">Choose the active recording</option>{windowsRecording?.sessionId && windowsRecording.state === "recording" && <option value={windowsRecording.sessionId}>{windowsRecording.sessionId}</option>}
        </select></label>
        <label>Display<select value={windowsLiveDisplay} onChange={(event) => setWindowsLiveDisplay(event.target.value)}><option value="">Choose a display</option>{windowsDevices?.displays.filter((display) => selectedDisplays.includes(display.id)).map((display) => <option key={display.id} value={display.id}>{display.width}×{display.height} · {display.id}</option>)}</select></label>
        <label className="checkbox-row"><input type="checkbox" checked={liveMicrophoneConsent} onChange={(event) => setLiveMicrophoneConsent(event.target.checked)} />I consent to sending my captured microphone audio to active live reviewers for this session.</label>
        <label className="checkbox-row"><input type="checkbox" checked={liveCameraConsent} onChange={(event) => setLiveCameraConsent(event.target.checked)} />I consent to sending video from my selected camera to active live reviewers for this session.</label>
        {windowsRecording?.systemAudioCaptured && <label className="checkbox-row"><input type="checkbox" checked={liveSystemAudioConsent} onChange={(event) => setLiveSystemAudioConsent(event.target.checked)} />I consent to sending recorded system audio to active live reviewers for this session.</label>}
        <div className="small-note">Each selected source is checked against host policy and recorded as session-bound consent before publishing starts. System audio can be published only when selected for recording.</div>
        <button className="primary" disabled={!liveSessionId || !windowsLiveDisplay || windowsRecording?.state !== "recording" || windowsRecording.sessionId !== liveSessionId} onClick={() => void startLivePublisher()}>Start display live view</button>
      </div>}
      </> : <>
      <div className="section-title"><div><div className="eyebrow">LIVE VIEW CONTROL</div><h3>Publisher lease</h3></div><span className="tag">{livePublisher?.state.toUpperCase() ?? "CHECKING"}</span></div>
      <p className="small-note">The server grants a publisher lease only while an authorized reviewer is viewing. Native LiveKit media is not connected for this platform; this control panel sends no camera, screen, or audio.</p>
      {livePublisher?.leaseId ? <div className="capture-controls">
        <div className="small-note">Lease {livePublisher.leaseId} · room {livePublisher.room ?? "—"} · expires {livePublisher.expiresAt ? new Date(livePublisher.expiresAt * 1000).toLocaleTimeString() : "—"}</div>
        <div className="small-note">{livePublisher.message}</div>
        <div className="button-row"><button className="quiet" onClick={() => void renewLivePublisher()} disabled={livePublisher.state === "expired"}>Renew lease</button><button className="quiet" onClick={() => void stopLivePublisher()}>Release lease</button></div>
      </div> : <div className="capture-controls">
        <label>Admitted session<select value={liveSessionId} onChange={(event) => setLiveSessionId(event.target.value)}>
          <option value="">Choose a session</option>{sessions.filter((item) => item.status === "admitted" || item.status === "recording").map((item) => <option key={item.id} value={item.id}>{item.id}</option>)}
        </select></label>
        <button className="primary" disabled={!liveSessionId} onClick={() => void startLivePublisher()}>Acquire publisher lease</button>
      </div>}
      </>}
    </section>
    <footer><span>Toolkit foundation · {status?.capture.note ?? "Native recording is not yet connected"}</span><span>Privacy-first · Evidence stays local until confirmed</span></footer>
  </main>;
}

function calibrationTargetStyle(target: string): CSSProperties {
  const positions: Record<string, [string, string]> = {
    top_left: ["5%", "5%"], top_center: ["50%", "5%"], top_right: ["95%", "5%"],
    middle_left: ["5%", "50%"], center: ["50%", "50%"], middle_right: ["95%", "50%"],
    bottom_left: ["5%", "95%"], bottom_center: ["50%", "95%"], bottom_right: ["95%", "95%"],
  };
  const [left, top] = positions[target] ?? ["50%", "50%"];
  return { left, top };
}

function calibrationCopyStyle(target: string | null): CSSProperties {
  const corner: Record<string, "topLeft" | "topRight" | "bottomLeft" | "bottomRight"> = {
    top_left: "bottomRight", top_center: "bottomLeft", top_right: "bottomLeft",
    middle_left: "topRight", center: "topLeft", middle_right: "topLeft",
    bottom_left: "topRight", bottom_center: "topLeft", bottom_right: "topLeft",
  };
  const selected = corner[target ?? ""] ?? "topLeft";
  const style: CSSProperties = { top: "auto", right: "auto", bottom: "auto", left: "auto" };
  if (selected.startsWith("top")) style.top = 20;
  else style.bottom = 20;
  if (selected.endsWith("Left")) style.left = 24;
  else style.right = 24;
  return style;
}

function currentTargetSamples(status: GazeCalibrationStatus): number {
  const targets = ["top_left", "top_center", "top_right", "middle_left", "center", "middle_right", "bottom_left", "bottom_center", "bottom_right"];
  const index = status.nextTarget ? targets.indexOf(status.nextTarget) : -1;
  return index >= 0 ? status.samplesPerTarget[index] ?? 0 : 0;
}

export default App;
