import type { NativeReason } from "./i18n";
import { Channel, invoke } from "@tauri-apps/api/core";

export type CaptureAvailability = {
  state: "not_implemented" | "available" | "permission_required" | "unavailable";
  platform: string;
  requiredSources: string[];
  note: string;
};

export type DesktopStatus = {
  machineMode?: boolean;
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

export type LocalSession = { id: string; status: string; createdAt: number; recordingDeadline: number; uploadDeadline: number; pendingSegments: number; confirmedSegments: number; waitingRetrySegments: number; interruptedSegments: number; lastUploadError: string | null; lastUploadReason?: NativeReason | null; submissionRequested: boolean };
export type AuthorizationStatus = {
  state: "signed_out" | "authorizing" | "processing" | "admitted" | "completed" | "error" | "unavailable";
  message: string;
  reason?: NativeReason | null;
  sessionId: string | null;
  expiresAt?: number | null;
  browserReady?: boolean;
  retryAdmission?: boolean;
  savedSessionId?: string;
};
export type UploadStatus = {
  sessionId: string;
  pendingBytes: number;
  confirmedBytes: number;
  transferredBytes: number;
  bytesPerSecond: number;
  activeSegments: number;
  sendingSegments: number;
  nextRetryAt: number | null;
  submissionRequested: boolean;
  submissionLocked: boolean;
  submissionError: string | null; submissionErrorReason?: NativeReason | null;
};
export type RecordingPreviewFrame =
  | { kind: "video"; sourceId: string; image: string }
  | { kind: "audio"; sourceId: string; level: number };
export type CaptureSource = { unavailable?: boolean; id: string; label: string; kind: "display" | "camera" | "microphone" | "systemAudio" };
export type MacCaptureStatus = {
  state: string; sessionId: string | null; originNanoseconds: number | null;
  recordingId: string | null; sourceIds: string[];
  lastError: string | null; importedSegments: number; coverageRecords: number;
};
export type LinuxAudioDevice = { id: string; label: string; role: "microphone" | "systemAudio" | null; defaultMonitor?: boolean };
export type LinuxAudioSelection = { deviceId: string; role: "microphone" | "systemAudio" };
export type LinuxCameraDevice = { id: string; label: string };
export type LinuxCaptureStatus = {
  state: string; portalConsent: string; displayStreams: Array<{ sourceId: string; nodeId: number; position: [number, number] | null; size: [number, number] | null }>;
  activeAudio: Array<{ sourceId: string; deviceId: string; label: string; role: string; droppedCallbacks: number }>;
  cameras: Array<{ id: string; sourceId: string }>;
  cameraCapture: string; cameraDeviceId: string | null; evidencePipeline: string; recordingReady: boolean; blockers: string[];
};
export type LinuxRecorderStatus = { state: string; recordingId: string | null; muxer: string; sessionId: string | null; finalizedSegments: number; coverageRecords: number; lastError: string | null };
export type LiveMediaSource = "screen_share" | "camera" | "microphone" | "system_audio";
export type RecordingPolicy = {
  devicePolicy?: { require_camera: boolean; require_microphone: boolean; strict: boolean };
  sessionId: string;
  version: number;
  required: boolean;
  canPublish: boolean;
  allowedSources: LiveMediaSource[];
};
export type PolicyStatus = { policy: RecordingPolicy; online: boolean };
export type ReviewerLiveStatus = {
  state: "idle" | "disabled" | "waiting" | "starting" | "publishing" | "stopping" | "releasing" | "failed";
  recordingId: string | null;
  required: boolean | null;
  sessionRequired: boolean;
  canPublish: boolean;
  message: string;
  reason?: NativeReason | null;
  tracks: { id: string; kind: LiveMediaSource; number: number }[];
};
export type WindowsCaptureDevices = {
  displays: Array<{ id: string; width: number; height: number }>;
  cameras: Array<{ id: string; label: string }>;
  microphones: Array<{ id: string; label: string }>;
};
export type WindowsRecordingStatus = {
  state: string; sessionId: string | null; recordingId: string | null; elapsedMs: number; finalizedSegments: number;
  cameras: Array<{ id: string; label: string; sourceId: string }>;
  microphones: Array<{ id: string; label: string; sourceId: string }>;
  displayIds: string[]; cameraDeviceId: string | null; microphoneCaptured: boolean;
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
  installSignedUpdate: (rid: number, onProgress: (phase: "downloading" | "verified") => void) =>
    invoke<void>("install_signed_update", { rid, progress: new Channel(onProgress) }),
  recordingPreview: (recordingId: string) =>
    invoke<RecordingPreviewFrame[]>("read_recording_preview", { recordingId }),
  closeWindow: (allowPending: boolean) => invoke<void>("close_participant_window", { allowPending }),
  sessions: () => invoke<LocalSession[]>("local_sessions"),
  createDraft: () => invoke<LocalSession>("create_local_session"),
  pendingEvents: (limit = 100) => invoke<EngineEvent[]>("pending_events", { limit }),
  authorizationStatus: () => invoke<AuthorizationStatus>("authorization_status"),
  beginAuthorization: () => invoke<AuthorizationStatus>("begin_authorization"),
  cancelAuthorization: () => invoke<AuthorizationStatus>("cancel_authorization"),
  reopenAuthorization: () => invoke<void>("reopen_authorization"),
  retryAdmission: () => invoke<AuthorizationStatus>("retry_admission"),
  restoreSavedAuthorization: (sessionId: string) => invoke<AuthorizationStatus>("restore_saved_authorization", { sessionId }),
  uploadStatus: (sessionId: string) => invoke<UploadStatus>("upload_status", { sessionId }),
  retryUploads: (sessionId: string) => invoke<void>("retry_uploads", { sessionId }),
  setSubmissionRequested: (sessionId: string, requested: boolean) =>
    invoke<void>("set_submission_requested", { sessionId, requested }),
  cleanupSessionFiles: (sessionId: string) =>
    invoke<SessionCompletionReport>("cleanup_session_files", { sessionId }),
  macCaptureDevices: () => invoke<CaptureSource[]>("mac_capture_devices"),
  macCaptureStatus: () => invoke<MacCaptureStatus>("mac_capture_status"),
  macCaptureStart: (sessionId: string, sourceIds: string[], reviewerLive: boolean, expectedPolicy: RecordingPolicy) =>
    invoke<MacCaptureStatus>("mac_capture_start", { sessionId, sourceIds, captureAll: true, reviewerLive, expectedPolicy }),
  macCaptureStop: (recordingId: string) => invoke<MacCaptureStatus>("mac_capture_stop", { recordingId }),
  demoDevices: () => invoke<CaptureSource[]>("demo_devices"),
  demoRecordingStatus: () => invoke<MacCaptureStatus>("demo_recording_status"),
  demoStartRecording: (sessionId: string, sourceIds: string[], reviewerLive: boolean, expectedPolicy: RecordingPolicy) =>
    invoke<MacCaptureStatus>("demo_start_recording", { sessionId, sourceIds, reviewerLive, expectedPolicy }),
  demoStopRecording: (recordingId: string) => invoke<MacCaptureStatus>("demo_stop_recording", { recordingId }),
  linuxAudioDevices: () => invoke<LinuxAudioDevice[]>("linux_audio_devices"),
  linuxCameraDevices: () => invoke<LinuxCameraDevice[]>("linux_camera_devices"),
  linuxCaptureStatus: () => invoke<LinuxCaptureStatus>("linux_capture_status"),
  linuxEndRawCapture: () => invoke<LinuxCaptureStatus>("linux_end_raw_capture"),
  linuxRecorderStatus: () => invoke<LinuxRecorderStatus>("linux_recording_status"),
  linuxStartRecording: (sessionId: string, audioSources: LinuxAudioSelection[], cameraDeviceIds: string[], reviewerLive: boolean, expectedPolicy: RecordingPolicy) =>
    invoke<LinuxCaptureStatus>("linux_start_recording", { sessionId, audioSources, cameraDeviceIds, reviewerLive, expectedPolicy }),
  linuxStopRecording: (recordingId: string) => invoke<LinuxRecorderStatus>("linux_stop_recording", { recordingId }),
  recordingPolicy: (sessionId: string) => invoke<PolicyStatus>("recording_policy", { sessionId }),
  reviewerLiveStatus: () => invoke<ReviewerLiveStatus>("reviewer_live_status"),
  setReviewerLive: (recordingId: string, enabled: boolean) =>
    invoke<ReviewerLiveStatus>("set_reviewer_live", { recordingId, enabled }),
  windowsCaptureDevices: () => invoke<WindowsCaptureDevices>("windows_capture_devices"),
  windowsRecordingStatus: () => invoke<WindowsRecordingStatus>("windows_recording_status"),
  windowsRecordingStart: (sessionId: string, displayIds: string[], cameraDeviceIds: string[], microphoneDeviceIds: string[], systemAudio: boolean, reviewerLive: boolean, expectedPolicy: RecordingPolicy) =>
    invoke<WindowsRecordingStatus>("windows_recording_start", {
      sessionId, displayIds, cameraDeviceIds, microphoneDeviceIds, systemAudio, captureAll: true, reviewerLive, expectedPolicy,
      cameraDeviceId: cameraDeviceIds[0] ?? "", microphone: microphoneDeviceIds.length > 0,
    }),
  windowsRecordingStop: (recordingId: string) => invoke<WindowsRecordingStatus>("windows_recording_stop", { recordingId }),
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
