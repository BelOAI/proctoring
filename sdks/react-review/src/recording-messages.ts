export type Translate = (key: string, values?: Record<string, string | number>) => string;
const english: Record<string, string> = {
  missedCheck: "On-device check missed", serverSample: "Server sample", partialResult: "Partial result", faceCount: "Faces detected {count}",
  recording: "Recording review", sources: "Sources", reports: "Review log", contest: "Contest",
  note: "Add note", noteSaved: "Note saved", noteError: "Could not save note", noteLabel: "Review note",
  save: "Save", cancel: "Cancel", primary: "Make primary", hide: "Hide", show: "Show",
  sound: "Toggle audio", speed: "Playback speed", all: "All", finding: "Finding",
  transcript: "Transcript", technical: "Technical event", comment: "Reviewer note",
  noReports: "No review entries", buffering: "Buffering recording", gap: "Capture gap",
  pending: "Upload or validation pending", invalid: "Media validation failed",
  unavailable: "Recording media unavailable", noEvidence: "No playable evidence at this time",
  unsupported: "This browser does not support the recording player",
  play: "Play", pause: "Pause", refresh: "Refresh", timeline: "Recording timeline",
  timelineTime: "Playback position", timelineEarlier: "Earlier", timelineLater: "Later",
  timelineZoomIn: "Zoom in", timelineZoomOut: "Zoom out", scoreAt: "Score {score}",
  scoreHint: "Best score", scoreTrack: "Score", contestTrack: "Contest", reportTrack: "Review",
  marksTrack: "Notes", loading: "Loading recording", range: "End of note interval",
  reportType: "Report type", primaryStream: "Primary stream", openPanel: "Review panel", closePanel: "Close review panel",
  sourceLoading: "Loading review data…", sourceUnavailable: "Review data is temporarily unavailable",
};
export const defaultTranslate: Translate = (key, values) =>
  (english[key] ?? key).replace(/\{(\w+)\}/g, (placeholder, name: string) => String(values?.[name] ?? placeholder));
