import type { PlaybackObject, ReviewCoverage } from "./index.js";

export type RecordingObject = PlaybackObject & { expires_at?: number | null; size_bytes?: number };
export type RecordingRun = { id: string; start: number; end: number; objects: RecordingObject[] };
export type RecordingTrack = {
  id: string;
  video: boolean;
  ranges: ReviewCoverage[];
  objects: RecordingObject[];
  runs: RecordingRun[];
};

const WINDOW_MS = 300_000;
const MAX_OBJECTS = 16;
const validSpan = (value: { started_at_ms: number; ended_at_ms: number }) =>
  Number.isSafeInteger(value.started_at_ms) && value.started_at_ms >= 0 &&
  Number.isSafeInteger(value.ended_at_ms) && value.ended_at_ms > value.started_at_ms;

export function groupRecordingTracks(objects: RecordingObject[], coverage: ReviewCoverage[]): RecordingTrack[] {
  const tracks = new Map<string, RecordingTrack>();
  const track = (id: string) => {
    const previous = tracks.get(id);
    if (previous) return previous;
    const next: RecordingTrack = { id, video: /^(camera|display|screen)(:|$)/i.test(id), ranges: [], objects: [], runs: [] };
    tracks.set(id, next);
    return next;
  };
  for (const range of coverage) if (validSpan(range)) track(range.source_id).ranges.push(range);
  for (const object of objects) {
    if (!validSpan(object)) continue;
    const source = track(object.source_id);
    source.video ||= object.content_type.startsWith("video/");
    source.objects.push(object);
  }

  for (const source of tracks.values()) {
    source.objects.sort((a, b) => a.started_at_ms - b.started_at_ms);
    let run: RecordingRun | undefined;
    for (const object of source.objects) {
      if (!object.url || object.media_validation_status !== "valid") {
        run = undefined;
        continue;
      }
      const start = object.started_at_ms;
      const end = object.ended_at_ms;
      if (run && start < run.end) throw new Error("Recording contains overlapping playback objects");
      if (!run || start !== run.end || end - run.start > WINDOW_MS || run.objects.length >= MAX_OBJECTS) {
        run = { id: "", start, end, objects: [] };
        source.runs.push(run);
      }
      run.objects.push(object);
      run.end = end;
      run.id = run.objects.map(item => item.object_id).join("/");
    }
  }
  return [...tracks.values()];
}

const objectUri = (id: string) => `https://recording.invalid/${encodeURIComponent(id)}`;

export function recordingPlaylist(run: RecordingRun) {
  const durations = run.objects.map(object => (object.ended_at_ms - object.started_at_ms) / 1000);
  const lines = [
    "#EXTM3U", "#EXT-X-VERSION:7", "#EXT-X-PLAYLIST-TYPE:VOD", "#EXT-X-MEDIA-SEQUENCE:0",
    `#EXT-X-TARGETDURATION:${Math.ceil(Math.max(...durations))}`,
  ];
  for (const [index, object] of run.objects.entries()) {
    if (index) lines.push("#EXT-X-DISCONTINUITY");
    const uri = objectUri(object.object_id);
    lines.push(`#EXT-X-MAP:URI="${uri}"`, `#EXTINF:${durations[index].toFixed(3)},`, uri);
  }
  return [...lines, "#EXT-X-ENDLIST", ""].join("\n");
}

export function signedRecordingUrl(value: string) {
  const url = new URL(value);
  const local = ["localhost", "127.0.0.1", "[::1]"].includes(url.hostname);
  if ((url.protocol !== "https:" && !(local && url.protocol === "http:")) ||
      url.username || url.password || url.hash) throw new Error("Invalid playback storage URL");
  return url.href;
}
