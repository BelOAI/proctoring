import { type Failure, type Translator } from "./i18n";
import {
  engine, type DesktopStatus, type GazeCalibrationStatus, type LinuxCaptureStatus,
  type LocalSession, type PolicyStatus, type RecordingPolicy, type ReviewerLiveStatus,
  type MacCaptureStatus, type LinuxRecorderStatus,
  type WindowsRecordingStatus,
} from "./engine";

export type Device = { id: string; label: string; unavailable?: boolean };
type Display = Device & { dimensions?: { number: number; width: string; height: string } };
export type Devices = { cameraChecked?: boolean; displays: Display[]; cameras: Device[]; microphones: Device[]; audioMonitors: Device[]; defaultSystemAudio: string };
export type Setup = { systemAudio: string };
export const emptyDevices: Devices = { displays: [], cameras: [], microphones: [], audioMonitors: [], defaultSystemAudio: "" };
export const emptySetup: Setup = { systemAudio: "" };
export type Recorder = MacCaptureStatus | LinuxRecorderStatus | WindowsRecordingStatus;
export type Capture = { recorder: Recorder | null; linux: LinuxCaptureStatus | null };

export const supportsCapture = (platform: string | undefined) =>
  platform === "macos" || platform === "windows" || platform === "linux" || platform === "virtual";

const isCaptureActive = (state: string | undefined) =>
  state === "starting" || state === "recording" || state === "stopping"
  || state === "recovering" || state === "raw_capture_only";

export function captureActive(snapshot: Capture | null) {
  return isCaptureActive(snapshot?.recorder?.state) || isCaptureActive(snapshot?.linux?.state);
}

export function capturePhase(snapshot: Capture | null) {
  if (snapshot?.linux?.state === "raw_capture_only") return "screenOnly";
  if (snapshot?.linux?.state === "starting") return "waitingPermission";
  const state = snapshot?.recorder?.state;
  const labels = {
    starting: "starting", recording: "recording", stopping: "stopping",
    recovering: "recovering", failed: "recordingInterrupted", deadline_reached: "recordingWindowEnded",
  } as const;
  return (state && Object.hasOwn(labels, state) ? labels[state as keyof typeof labels] : "idle");
}

export function publisherActive(publisher: ReviewerLiveStatus | null | undefined) {
  return publisher?.state === "starting" || publisher?.state === "publishing";
}

export function readRecorder(platform: string): Promise<Recorder | null> {
  if (platform === "virtual") return engine.demoRecordingStatus();
  if (platform === "macos") return engine.macCaptureStatus();
  if (platform === "windows") return engine.windowsRecordingStatus();
  if (platform === "linux") return engine.linuxRecorderStatus();
  return Promise.resolve(null);
}

export async function readCapture(platform: string): Promise<Capture> {
  const [recorder, linux] = await Promise.all([
    readRecorder(platform),
    platform === "linux" ? engine.linuxCaptureStatus() : null,
  ]);
  return { recorder, linux };
}

export function readGaze(platform: string): Promise<GazeCalibrationStatus | null> {
  if (platform === "macos") return engine.macGazeCalibrationStatus();
  if (platform === "windows") return engine.windowsGazeCalibrationStatus();
  if (platform === "linux") return engine.linuxGazeCalibrationStatus();
  return Promise.resolve(null);
}

export async function readDevices(platform: string): Promise<Devices> {
  if (platform === "windows") {
    const { displays, cameras, microphones } = await engine.windowsCaptureDevices();
    return {
      ...emptyDevices,
      displays: displays.map((display, index) => ({
        id: display.id, label: display.id, dimensions: { number: index + 1, width: String(display.width), height: String(display.height) },
      })),
      cameras,
      microphones,
    };
  }
  if (platform === "macos" || platform === "virtual") {
    const sources = platform === "virtual" ? await engine.demoDevices() : await engine.macCaptureDevices();
    return {
      ...emptyDevices,
      displays: sources.filter(source => source.kind === "display"),
      cameras: sources.filter(source => source.kind === "camera"),
      microphones: sources.filter(source => source.kind === "microphone"),
    };
  }
  if (platform === "linux") {
    const audio = await engine.linuxAudioDevices();
    return {
      ...emptyDevices,
      cameraChecked: false,
      microphones: audio.filter(device => device.role === "microphone"),
      audioMonitors: audio.filter(device => device.role === "systemAudio"),
      defaultSystemAudio: audio.find(device => device.defaultMonitor)?.id ?? "",
    };
  }
  return emptyDevices;
}

export function canSendEvidence(session: LocalSession) {
  return ["admitted", "recording", "uploading"].includes(session.status);
}

export function deadlinePassed(deadline: number) {
  return deadline > 0 && deadline * 1000 <= Date.now();
}

export function policyStartBlocker(status: PolicyStatus | null, error: Failure | null) {
  if (error) return "verifyRules";
  if (!status) return "checkingRules";
  if (status.policy.required && !status.online) return "connectBeforeStart";
  return undefined;
}

export function startRecordingBlocker(status: DesktopStatus | null, capture: Capture | null,
  session: LocalSession | undefined, devices: Devices, setup: Setup, policy?: RecordingPolicy) {
  if (!status || !capture) return "checkingRecorderBlock";
  const platform = status.capture.platform;
  if (!supportsCapture(platform) || ["unavailable", "not_implemented"].includes(status.capture.state)) {
    return "platformUnavailable";
  }
  if (captureActive(capture)) return "waitCapture";
  if (session?.status !== "admitted") return "chooseAdmitted";
  if (session.recordingDeadline <= 0) return "noRecordingWindow";
  if (deadlinePassed(session.recordingDeadline)) return "windowClosed";
  const rules = policy?.devicePolicy;
  if (platform === "linux" && devices.cameraChecked === false) return "cameraAccessBeforeStart";
  if (rules?.strict !== false && [...devices.cameras, ...devices.microphones].some(device => device.unavailable)) {
    return "refreshUnavailableInputs";
  }
  if (!devices.cameras.some(device => !device.unavailable) && rules?.require_camera !== false) {
    return platform === "linux" && !devices.cameraChecked ? "cameraAccessBeforeStart" : "connectCamera";
  }
  if (!devices.microphones.some(device => !device.unavailable) && rules?.require_microphone !== false) return "connectMicrophone";
  if (platform !== "linux" && !devices.displays.length) return "connectDisplay";
  if (platform === "linux" && setup.systemAudio
    && !devices.audioMonitors.some(device => device.id === setup.systemAudio)) {
    return "chooseSystemAudio";
  }
  return undefined;
}

export type EffectiveSources = { displays: Device[]; cameras: Device[]; microphones: Device[]; systemAudio?: string };

export function deviceDisplayName(device: Display, t: Translator) {
  return device.dimensions ? t("displayDimensions", device.dimensions) : device.label;
}

export function effectiveSources(capture: Capture, devices: Devices, t: Translator): EffectiveSources {
  const { recorder, linux } = capture;
  if (linux) return {
    displays: linux.displayStreams.map((stream, index) => ({
      id: stream.sourceId, label: stream.size
        ? t("displayDimensions", { number: index + 1, width: String(stream.size[0]), height: String(stream.size[1]) })
        : t("displayNumber", { number: index + 1 }),
    })),
    cameras: linux.cameras.map((camera, index) => ({
      id: camera.sourceId, label: label(devices.cameras, camera.id, t("cameraNumber", { number: index + 1 })) ?? camera.id,
    })),
    microphones: linux.activeAudio.filter(source => source.role === "microphone")
      .map(source => ({ id: source.sourceId, label: source.label })),
    systemAudio: linux.activeAudio.find(source => source.role === "systemAudio")?.label,
  };
  if (recorder && "displayIds" in recorder) return {
    displays: displayLabels(recorder.displayIds, devices, t),
    cameras: recorder.cameras.map(source => ({ id: source.sourceId, label: label(devices.cameras, source.id, source.label) ?? source.label })),
    microphones: recorder.microphones.map(source => ({ id: source.sourceId, label: source.label })),
    systemAudio: recorder.systemAudioCaptured ? t("windowsAudio") : undefined,
  };
  if (recorder && "sourceIds" in recorder) return {
    displays: displayLabels(recorder.sourceIds.filter(id => id.startsWith("display:")), devices, t),
    cameras: recorder.sourceIds.filter(id => id.startsWith("camera:")).map((id, index) => ({
      id, label: label(devices.cameras, id, t("cameraNumber", { number: index + 1 })) ?? id,
    })),
    microphones: recorder.sourceIds.filter(id => id.startsWith("microphone:")).map((id, index) => ({
      id, label: label(devices.microphones, id, t("microphoneNumber", { number: index + 1 })) ?? id,
    })),
    systemAudio: recorder.sourceIds.some(id => id.startsWith("systemAudio:")) ? t("macAudio") : undefined,
  };
  return { displays: [], cameras: [], microphones: [] };
}

function label(devices: Device[], id: string | null | undefined, fallback: string) {
  return id ? devices.find(device => device.id === id)?.label ?? fallback : undefined;
}

function displayLabels(ids: string[], devices: Devices, t: Translator) {
  return ids.map((id, index) => {
    const device = devices.displays.find(display => display.id === id);
    return { id, label: device ? deviceDisplayName(device, t) : t("displayNumber", { number: index + 1 }) };
  });
}

export async function startRecording(platform: string, sessionId: string, devices: Devices, setup: Setup,
  reviewerLive: boolean, policy: RecordingPolicy) {
  const displays = devices.displays.map(source => source.id);
  const cameras = devices.cameras.map(source => source.id);
  const microphones = devices.microphones.map(source => source.id);
  if (platform === "virtual") {
    await engine.demoStartRecording(sessionId, [...displays, ...cameras, ...microphones], reviewerLive, policy);
  } else if (platform === "windows") {
    await engine.windowsRecordingStart(sessionId, displays, cameras, microphones, Boolean(setup.systemAudio), reviewerLive, policy);
  } else if (platform === "linux") {
    await engine.linuxStartRecording(sessionId, [
      ...microphones.map(deviceId => ({ deviceId, role: "microphone" as const })),
      ...(setup.systemAudio ? [{ deviceId: setup.systemAudio, role: "systemAudio" as const }] : []),
    ], cameras, reviewerLive, policy);
  } else {
    await engine.macCaptureStart(sessionId, [
      ...displays, ...cameras, ...microphones,
      ...(setup.systemAudio ? ["systemAudio:auto"] : []),
    ], reviewerLive, policy);
  }
}

export function stopRecording(platform: string, recordingId: string) {
  if (platform === "virtual") return engine.demoStopRecording(recordingId);
  if (platform === "linux") return engine.linuxStopRecording(recordingId);
  if (platform === "windows") return engine.windowsRecordingStop(recordingId);
  return engine.macCaptureStop(recordingId);
}

export function startCalibration(platform: string, session: string, display: string) {
  if (platform === "linux") return engine.linuxGazeCalibrationStart(session, display);
  if (platform === "windows") return engine.windowsGazeCalibrationStart(session, display);
  return engine.macGazeCalibrationStart(session, display);
}

export function finishCalibration(platform: string, saved: boolean) {
  if (platform === "linux") return saved ? engine.linuxGazeCalibrationClose() : engine.linuxGazeCalibrationCancel();
  if (platform === "windows") return saved ? engine.windowsGazeCalibrationClose() : engine.windowsGazeCalibrationCancel();
  return saved ? engine.macGazeCalibrationClose() : engine.macGazeCalibrationCancel();
}
