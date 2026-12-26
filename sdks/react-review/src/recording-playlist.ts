import type { PlaybackObject, ReviewCoverage } from "./index.js";

export type RecordingObject = PlaybackObject & { expires_at?: number | null; size_bytes?: number };
export type ServerPlaylist = { source_id: string; start_ms: number; end_ms: number; object_ids: string[]; manifest: string };
export type RecordingRun = { manifest: string; id: string; start: number; end: number; objects: RecordingObject[] };
export type RecordingTrack = {
  id: string;
  video: boolean;
  ranges: ReviewCoverage[];
  objects: RecordingObject[];
  runs: RecordingRun[];
};

const validSpan = (value: { started_at_ms: number; ended_at_ms: number }) =>
  Number.isSafeInteger(value.started_at_ms) && value.started_at_ms >= 0 &&
  Number.isSafeInteger(value.ended_at_ms) && value.ended_at_ms > value.started_at_ms;

export function groupRecordingTracks(objects: RecordingObject[], coverage: ReviewCoverage[], playlists: ServerPlaylist[]): RecordingTrack[] {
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

  const byId = new Map(objects.map(object => [object.object_id, object]));
  for (const playlist of playlists) {
    const source = track(playlist.source_id);
    let offset = playlist.start_ms;
    if (!playlist.object_ids.length || playlist.object_ids.length > 16 ||
        !playlist.manifest.startsWith("#EXTM3U\n") || !playlist.manifest.endsWith("#EXT-X-ENDLIST\n")) {
      throw new Error("Invalid server playlist");
    }
    const media = playlist.object_ids.map(id => {
      const item = byId.get(id);
      if (!item?.url || !validSpan(item) || item.media_validation_status !== "valid" ||
          item.source_id !== source.id || item.started_at_ms !== offset) throw new Error("Invalid playlist object");
      offset = item.ended_at_ms;
      return item;
    });
    if (offset !== playlist.end_ms) throw new Error("Playlist does not match the recording timeline");
    source.runs.push({ id: playlist.object_ids.join("/"), start: playlist.start_ms, end: offset,
      manifest: playlist.manifest, objects: media });
  }
  for (const source of tracks.values()) {
    source.objects.sort((a, b) => a.started_at_ms - b.started_at_ms);
    source.runs.sort((a, b) => a.start - b.start);
    if (source.runs.some((run, i) => i > 0 && run.start < source.runs[i-1].end)) {
      throw new Error("Recording contains overlapping playback runs");
    }
  }
  return [...tracks.values()];
}

export function signedRecordingUrl(value: string) {
  const url = new URL(value);
  const local = ["localhost", "127.0.0.1", "[::1]"].includes(url.hostname);
  if ((url.protocol !== "https:" && !(local && url.protocol === "http:")) ||
      url.username || url.password || url.hash) throw new Error("Invalid playback storage URL");
  return url.href;
}
