import { invoke } from "@tauri-apps/api/core";

export type CaptureAvailability = {
  state: "not_implemented" | "available" | "permission_required" | "unavailable";
  platform: string;
  requiredSources: string[];
  note: string;
};

export type DesktopStatus = {
  version: string;
  updateChannel: string;
  capture: CaptureAvailability;
  authorization: AuthorizationStatus;
  integration: {
    state: "not_configured" | "configured" | "ready";
    blockers: string[];
  };
  queuedEvents: number;
  pendingEvidenceUploads: number;
  confirmedEvidenceUploads: number;
};

export type LocalSession = { id: string; status: string; createdAt: number; recordingDeadline: number; uploadDeadline: number; pendingSegments: number; confirmedSegments: number; waitingRetrySegments: number; interruptedSegments: number; lastUploadError: string | null };
export type AuthorizationStatus = {
  state: "signed_out" | "authorizing" | "processing" | "admitted" | "completed" | "error" | "unavailable";
  message: string;
  sessionId: string | null;
};
export type SessionSyncReport = {
  acknowledgedEvents: number | null;
  confirmedSegments: number;
  failedSegments: number;
};
export type CaptureSource = { id: string; label: string; kind: "display" | "camera" | "microphone" | "systemAudio" };
export type MacCaptureStatus = {
  state: string; sessionId: string | null; originNanoseconds: number | null;
  lastError: string | null; importedSegments: number; coverageRecords: number;
};
export type LinuxAudioDevice = { id: string; label: string };
export type LinuxAudioSelection = { deviceId: string; role: "microphone" | "systemAudio" };
export type LinuxCameraDevice = { id: string; label: string };
export type LinuxCaptureStatus = {
  state: string; portalConsent: string; displayStreams: Array<{ sourceId: string; nodeId: number; position: [number, number] | null; size: [number, number] | null }>;
  activeAudio: Array<{ deviceId: string; label: string; role: string; droppedCallbacks: number }>;
  cameraCapture: string; evidencePipeline: string; recordingReady: boolean; blockers: string[];
};
export type LinuxRecorderStatus = { state: string; muxer: string; sessionId: string | null; finalizedSegments: number; coverageRecords: number; lastError: string | null };
export type LivePublisherStatus = {
  state: string; sessionId: string | null; leaseId: string | null; expiresAt: number | null;
  tokenExpiresAt: number | null; livekitUrl: string | null; room: string | null;
  mediaTransport: string; message: string;
};
export type LinuxLivePublisherStatus = {
  state: string; sessionId: string | null; leaseId: string | null; room: string | null;
  expiresAt: number | null; transport: string; source: string; message: string;
  publishedFrames: number; droppedFrames: number; publishedAudioFrames: number; droppedAudioChunks: number;
  publishedCameraFrames: number; droppedCameraFrames: number;
  publishedSystemAudioFrames: number; droppedSystemAudioChunks: number;
};
export type WindowsLivePublisherStatus = {
  state: string; sessionId: string | null; leaseId: string | null; room: string | null;
  expiresAt: number | null; transport: string; source: string; message: string;
  publishedFrames: number; droppedFrames: number; publishedAudioFrames: number;
  droppedAudioChunks: number; publishedCameraFrames: number; droppedCameraFrames: number;
  publishedSystemAudioFrames: number; droppedSystemAudioChunks: number;
  leaseRelease: string;
};
export type MacLivePublisherStatus = LinuxLivePublisherStatus;
export type WindowsCaptureDevices = {
  displays: Array<{ id: string; width: number; height: number }>;
  cameras: Array<{ id: string; label: string }>;
};
export type WindowsRecordingStatus = {
  state: string; sessionId: string | null; elapsedMs: number; finalizedSegments: number;
  displayFrames: number; cameraFrames: number; audioChunks: number; coverageRecords: number; systemAudioCaptured: boolean;
  unavailableSources: number; droppedPackets: number; lastError: string | null;
};
export type GazeCalibrationStatus = {
  state: string; sessionId: string | null; displayId: string | null;
  nextTarget: string | null; completedTargets: number; totalTargets: number;
  samplesPerTarget: number[]; requiredSamplesPerTarget: number;
  calibrationId: string | null; message: string | null;
  backendAvailability: { available: boolean; reason: string | null };
};
export type WindowsGazeCalibrationStatus = GazeCalibrationStatus;
export type MacGazeCalibrationStatus = GazeCalibrationStatus;
export type LinuxGazeCalibrationStatus = GazeCalibrationStatus;
export type SessionCompletionReport = { manifest: { manifest_id: string; object_count: number; capture_status: string; storage_status: string; media_validation_status: string; review_status: string }; cleanedSegments: number };
export type EngineEvent = {
  id: string; sessionId: string; sequence: number; kind: string;
  payload: unknown; createdAt: number;
};

// All webview-to-engine calls go through this typed command boundary.
export const engine = {
  status: () => invoke<DesktopStatus>("desktop_status"),
  checkUpdateSafety: () => invoke<void>("check_update_safety"),
  sessions: () => invoke<LocalSession[]>("local_sessions"),
  createDraft: () => invoke<LocalSession>("create_local_session"),
  pendingEvents: (limit = 100) => invoke<EngineEvent[]>("pending_events", { limit }),
  authorizationStatus: () => invoke<AuthorizationStatus>("authorization_status"),
  beginAuthorization: (tourId: string) => invoke<AuthorizationStatus>("begin_authorization", { tourId }),
  syncSession: (sessionId: string) =>
    invoke<SessionSyncReport>("sync_session", { sessionId }),
  finalizeSession: (sessionId: string) =>
    invoke<SessionCompletionReport>("finalize_session", { sessionId }),
  macCaptureDevices: () => invoke<CaptureSource[]>("mac_capture_devices"),
  macCaptureStatus: () => invoke<MacCaptureStatus>("mac_capture_status"),
  macCaptureStart: (sessionId: string, sourceIds: string[]) =>
    invoke<MacCaptureStatus>("mac_capture_start", { sessionId, sourceIds }),
  macCaptureStop: () => invoke<MacCaptureStatus>("mac_capture_stop"),
  linuxAudioDevices: () => invoke<LinuxAudioDevice[]>("linux_audio_devices"),
  linuxCameraDevices: () => invoke<LinuxCameraDevice[]>("linux_camera_devices"),
  linuxCaptureStatus: () => invoke<LinuxCaptureStatus>("linux_capture_status"),
  linuxEndRawCapture: () => invoke<LinuxCaptureStatus>("linux_end_raw_capture"),
  linuxRecorderStatus: () => invoke<LinuxRecorderStatus>("linux_recording_status"),
  linuxStartRecording: (sessionId: string, audioSources: LinuxAudioSelection[], cameraDeviceId: string) =>
    invoke<LinuxCaptureStatus>("linux_start_recording", { sessionId, audioSources, cameraDeviceId }),
  linuxStopRecording: () => invoke<LinuxRecorderStatus>("linux_stop_recording"),
  livePublisherStatus: () => invoke<LivePublisherStatus>("live_publisher_status"),
  livePublisherStart: (sessionId: string) => invoke<LivePublisherStatus>("live_publisher_start", { sessionId }),
  livePublisherRenew: () => invoke<LivePublisherStatus>("live_publisher_renew"),
  livePublisherStop: () => invoke<LivePublisherStatus>("live_publisher_stop"),
  linuxLivePublisherStatus: () => invoke<LinuxLivePublisherStatus>("linux_live_publisher_status"),
  linuxLivePublisherStart: (sessionId: string, publishMicrophone = false, publishCamera = false, publishSystemAudio = false) => invoke<LinuxLivePublisherStatus>("linux_live_publisher_start", { sessionId, publishMicrophone, publishCamera, publishSystemAudio }),
  linuxLivePublisherStop: () => invoke<LinuxLivePublisherStatus>("linux_live_publisher_stop"),
  windowsLivePublisherStatus: () => invoke<WindowsLivePublisherStatus>("windows_live_publisher_status"),
  windowsLivePublisherStart: (sessionId: string, sourceId: string, publishMicrophone: boolean, publishCamera = false, publishSystemAudio = false) => invoke<WindowsLivePublisherStatus>("windows_live_publisher_start", { sessionId, sourceId, publishMicrophone, publishCamera, publishSystemAudio }),
  windowsLivePublisherStop: () => invoke<WindowsLivePublisherStatus>("windows_live_publisher_stop"),
  macLivePublisherStatus: () => invoke<MacLivePublisherStatus>("mac_live_publisher_status"),
  macLivePublisherStart: (sessionId: string, publishMicrophone = false, publishCamera = false, publishSystemAudio = false) => invoke<MacLivePublisherStatus>("mac_live_publisher_start", { sessionId, publishMicrophone, publishCamera, publishSystemAudio }),
  macLivePublisherStop: () => invoke<MacLivePublisherStatus>("mac_live_publisher_stop"),
  windowsCaptureDevices: () => invoke<WindowsCaptureDevices>("windows_capture_devices"),
  windowsRecordingStatus: () => invoke<WindowsRecordingStatus>("windows_recording_status"),
  windowsRecordingStart: (sessionId: string, displayIds: string[], cameraDeviceId: string, systemAudio: boolean, microphone: boolean) =>
    invoke<WindowsRecordingStatus>("windows_recording_start", { sessionId, displayIds, cameraDeviceId, systemAudio, microphone }),
  windowsRecordingStop: () => invoke<WindowsRecordingStatus>("windows_recording_stop"),
  windowsGazeCalibrationStatus: () => invoke<WindowsGazeCalibrationStatus>("windows_gaze_calibration_status"),
  windowsGazeCalibrationStart: (sessionId: string, displayId: string) =>
    invoke<WindowsGazeCalibrationStatus>("windows_gaze_calibration_start", { sessionId, displayId }),
  windowsGazeCalibrationCancel: () => invoke<WindowsGazeCalibrationStatus>("windows_gaze_calibration_cancel"),
  windowsGazeCalibrationClose: () => invoke<WindowsGazeCalibrationStatus>("windows_gaze_calibration_close"),
  macGazeCalibrationStatus: () => invoke<MacGazeCalibrationStatus>("mac_gaze_calibration_status"),
  macGazeCalibrationStart: (sessionId: string, displayId: string) =>
    invoke<MacGazeCalibrationStatus>("mac_gaze_calibration_start", { sessionId, displayId }),
  macGazeCalibrationCancel: () => invoke<MacGazeCalibrationStatus>("mac_gaze_calibration_cancel"),
  macGazeCalibrationClose: () => invoke<MacGazeCalibrationStatus>("mac_gaze_calibration_close"),
  linuxGazeCalibrationStatus: () => invoke<LinuxGazeCalibrationStatus>("linux_gaze_calibration_status"),
  linuxGazeCalibrationStart: (sessionId: string, displayId: string) =>
    invoke<LinuxGazeCalibrationStatus>("linux_gaze_calibration_start", { sessionId, displayId }),
  linuxGazeCalibrationCancel: () => invoke<LinuxGazeCalibrationStatus>("linux_gaze_calibration_cancel"),
  linuxGazeCalibrationClose: () => invoke<LinuxGazeCalibrationStatus>("linux_gaze_calibration_close"),
};
