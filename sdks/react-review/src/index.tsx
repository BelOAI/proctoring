import { useEffect, useId, useMemo, useRef, useState, type CSSProperties, type FormEvent, type KeyboardEvent as ReactKeyboardEvent, type SyntheticEvent } from "react";
import { technicalEventsToItems, type ReviewTechnicalEvent } from "./technical-events.js";
export { technicalEventsToItems } from "./technical-events.js";
export type { ReviewTechnicalEvent } from "./technical-events.js";
import "./style.css";

export type ReviewSegment = {
  id: string;
  url: string;
  startedAtMs: number;
  endedAtMs: number;
  mediaValidationStatus?: "pending" | "valid" | "invalid" | "unavailable";
  integrityVerification?: EvidenceIntegrityVerification;
};
export type ReviewSource = { id: string; label: string; kind: string; url?: string; segments?: ReviewSegment[]; coverage?: ReviewCoverage[] };
export type ReviewCoverage = {
  source_id: string;
  started_at_ms: number;
  ended_at_ms: number;
  state: "captured" | "gap" | "unavailable";
};
export type PlaybackObject = {
  object_id: string;
  source_id: string;
  started_at_ms: number;
  ended_at_ms: number;
  url: string;
  content_type: string;
  media_validation_status: "pending" | "valid" | "invalid" | "unavailable";
  integrity_verification: EvidenceIntegrityVerification;
};
export type EvidenceIntegrityVerification = {
  object_size: "provider_verified";
  storage_checksum: {
    method: "provider_sha256_full_object" | "multipart_etag_part_md5";
    value: string;
  };
  whole_object_sha256: "provider_verified" | "client_declared";
};
export type ReviewItem = {
  id: string;
  atMs: number;
  endMs?: number;
  type: "note" | "finding" | "technical" | "transcript";
  title: string;
  detail?: string;
  sourceId?: string;
  status?: string;
  provenance?: string;
};
export type ReviewTranscript = {
  transcript_id: string;
  source_id: string;
  started_at_ms: number;
  ended_at_ms: number;
  text: string;
  language?: string | null;
  status: "complete" | "partial" | "unavailable" | "failed";
  provenance: { component_id: string; component_version: string; model_id?: string | null; model_version?: string | null };
};
export type ReviewFinding = {
  finding_id: string;
  source_id: string;
  started_at_ms: number;
  ended_at_ms: number;
  finding_type?: string | null;
  severity?: "info" | "low" | "medium" | "high" | "critical" | null;
  summary: string;
  details: unknown;
  status: "detected" | "not_detected" | "unavailable" | "failed";
  provenance: { component_id: string; component_version: string; model_id?: string | null; model_version?: string | null };
};
export type ReviewWorkspaceProps = {
  durationMs: number;
  sources: ReviewSource[];
  items: ReviewItem[];
  /** Machine-generated analysis records. Kept separate from human annotations. */
  transcripts?: ReviewTranscript[];
  findings?: ReviewFinding[];
  /** Allowlisted capture/analysis telemetry; displayed apart from human notes. */
  technicalEvents?: ReviewTechnicalEvent[];
  onCreateNote?: (atMs: number, text: string, annotationId: string) => Promise<void> | void;
};

const safeDuration = (ms: number) => Number.isFinite(ms) ? Math.max(0, ms) : 0;
const timecode = (ms: number) => {
  const seconds = Math.max(0, Math.floor((Number.isFinite(ms) ? ms : 0) / 1000));
  const hours = Math.floor(seconds / 3600);
  const minutes = Math.floor((seconds % 3600) / 60);
  const remainder = seconds % 60;
  return hours
    ? `${String(hours).padStart(2, "0")}:${String(minutes).padStart(2, "0")}:${String(remainder).padStart(2, "0")}`
    : `${String(minutes).padStart(2, "0")}:${String(remainder).padStart(2, "0")}`;
};

/** Convert one or more playback pages into synchronized source tracks. */
export function groupPlaybackObjects(objects: PlaybackObject[], coverage: ReviewCoverage[] = []): ReviewSource[] {
  const groups = new Map<string, ReviewSegment[]>();
  const ranges = new Map<string, ReviewCoverage[]>();
  const kinds = new Map<string, string>();
  for (const range of coverage) {
    const items = ranges.get(range.source_id) ?? [];
    items.push(range);
    ranges.set(range.source_id, items);
    if (!groups.has(range.source_id)) groups.set(range.source_id, []);
  }
  for (const object of objects) {
    kinds.set(object.source_id, object.content_type.startsWith("video/") ? "video" : "audio");
    const segments = groups.get(object.source_id) ?? [];
    segments.push({
      id: object.object_id,
      url: object.url,
      startedAtMs: object.started_at_ms,
      endedAtMs: object.ended_at_ms,
      mediaValidationStatus: object.media_validation_status,
      integrityVerification: object.integrity_verification,
    });
    groups.set(object.source_id, segments);
  }
  return [...groups].map(([id, segments]) => ({
    id,
    label: id,
    kind: kinds.get(id) ?? "unknown",
    segments: segments.sort((a, b) => a.startedAtMs - b.startedAtMs),
    coverage: ranges.get(id) ?? [],
  }));
}

/** Convert machine results to review entries without presenting them as human conclusions. */
export function analysisResultsToItems(transcripts: ReviewTranscript[] = [], findings: ReviewFinding[] = []): ReviewItem[] {
  const transcriptItems: ReviewItem[] = transcripts.map(item => ({
    id: `transcript:${item.transcript_id}`,
    atMs: item.started_at_ms,
    endMs: item.ended_at_ms,
    type: "transcript",
    title: (item.status === "complete" || item.status === "partial") && item.text.trim() ? item.text : `Transcript ${item.status}`,
    detail: [item.status, item.language, `${item.provenance.component_id} ${item.provenance.component_version}`, item.provenance.model_id && item.provenance.model_version ? `${item.provenance.model_id} ${item.provenance.model_version}` : undefined].filter(Boolean).join(" · "),
    sourceId: item.source_id,
    status: item.status,
    provenance: `${item.provenance.component_id} ${item.provenance.component_version}`,
  }));
  const findingItems: ReviewItem[] = findings.map(item => ({
    id: `finding:${item.finding_id}`,
    atMs: item.started_at_ms,
    endMs: item.ended_at_ms,
    type: "finding",
    title: item.summary,
    detail: [item.status, item.finding_type, item.severity, `${item.provenance.component_id} ${item.provenance.component_version}`, item.provenance.model_id && item.provenance.model_version ? `${item.provenance.model_id} ${item.provenance.model_version}` : undefined].filter(Boolean).join(" · "),
    sourceId: item.source_id,
    status: item.status,
    provenance: `${item.provenance.component_id} ${item.provenance.component_version}`,
  }));
  return [...transcriptItems, ...findingItems];
}

/** A small imperative controller for embedding the review players elsewhere. */
export function createReviewPlayerController(getPlayers: () => Iterable<HTMLMediaElement>) {
  return {
    seek(timeMs: number) {
      const seconds = Math.max(0, Number.isFinite(timeMs) ? timeMs : 0) / 1000;
      for (const player of getPlayers()) {
        try { player.currentTime = player.duration ? Math.min(seconds, player.duration) : seconds; } catch { /* metadata may not be ready */ }
      }
    },
    async play() { await Promise.allSettled([...getPlayers()].map(player => player.play())); },
    pause() { for (const player of getPlayers()) player.pause(); },
    setPlaybackRate(rate: number) {
      if (!Number.isFinite(rate) || rate < 0.25 || rate > 4) throw new RangeError("Playback rate must be between 0.25 and 4");
      for (const player of getPlayers()) player.playbackRate = rate;
    },
  };
}

export function ReviewWorkspace({ durationMs, sources, items, transcripts = [], findings = [], technicalEvents = [], onCreateNote }: ReviewWorkspaceProps) {
  const workspace = useRef<HTMLElement>(null);
  const media = useRef(new Map<string, HTMLMediaElement>());
  const itemButtons = useRef(new Map<string, HTMLButtonElement>());
  const duration = safeDuration(durationMs);
  const timelineMax = Math.max(1, duration);
  const [zoom, setZoom] = useState(1);
  const [viewportStartMs, setViewportStartMs] = useState(0);
  const [currentMs, setCurrentMs] = useState(0);
  const [selected, setSelected] = useState<string | null>(null);
  const [selectedInterval, setSelectedInterval] = useState<{ startMs: number; endMs: number } | null>(null);
  const [intervalStart, setIntervalStart] = useState<number | null>(null);
  const [anchoringInterval, setAnchoringInterval] = useState(false);
  const [filter, setFilter] = useState("all");
  const [sourceFilter, setSourceFilter] = useState("all");
  const [draft, setDraft] = useState("");
  const [saving, setSaving] = useState(false);
  const [pendingNote, setPendingNote] = useState<{ atMs: number; text: string; id: string } | null>(null);
  const [noteMessage, setNoteMessage] = useState("");
  const [playing, setPlaying] = useState(false);
  const [playbackRate, setPlaybackRate] = useState(1);
  const [sidebarWidth, setSidebarWidth] = useState(310);
  const [selectedSources, setSelectedSources] = useState<Set<string>>(() => new Set(sources.map(source => source.id)));
  const knownSources = useRef(new Set(sources.map(source => source.id)));
  const resizingSidebar = useRef(false);
  const primaryId = sources.find(source => selectedSources.has(source.id))?.id;
  const activeSources = sources.filter(source => selectedSources.has(source.id));
  const viewportDurationMs = Math.max(1, timelineMax / zoom);
  const viewportEndMs = Math.min(timelineMax, viewportStartMs + viewportDurationMs);
  const visibleDurationMs = Math.max(1, viewportEndMs - viewportStartMs);
  const noteId = `proctor-review-note-${useId().replace(/:/g, "")}`;
  const analysisItems = useMemo(() => analysisResultsToItems(transcripts, findings), [transcripts, findings]);
  const technicalItems = useMemo(() => technicalEventsToItems(technicalEvents), [technicalEvents]);
  const allItems = useMemo(() => [...items, ...analysisItems, ...technicalItems], [items, analysisItems, technicalItems]);
  const selectedItem = allItems.find(item => item.id === selected);
  const player = useMemo(() => createReviewPlayerController(() => media.current.values()), []);
  const sourceOptions = useMemo(() => [...new Set(allItems.flatMap(item => item.sourceId ? [item.sourceId] : []))].sort(), [allItems]);
  const visibleItems = useMemo(() => allItems
    .filter(item => (filter === "all" || item.type === filter) && (sourceFilter === "all" || item.sourceId === sourceFilter))
    .slice().sort((a, b) => a.atMs - b.atMs), [allItems, filter, sourceFilter]);

  useEffect(() => {
    const added = sources.filter(source => !knownSources.current.has(source.id)).map(source => source.id);
    if (added.length) {
      setSelectedSources(current => new Set([...current, ...added]));
      added.forEach(id => knownSources.current.add(id));
    }
    for (const id of [...knownSources.current]) if (!sources.some(source => source.id === id)) knownSources.current.delete(id);
  }, [sources]);

  useEffect(() => {
    const maxStart = Math.max(0, timelineMax - viewportDurationMs);
    setViewportStartMs(start => {
      if (currentMs < start) return currentMs;
      if (currentMs > start + viewportDurationMs) return Math.min(maxStart, currentMs - viewportDurationMs * 0.8);
      return Math.min(start, maxStart);
    });
  }, [currentMs, timelineMax, viewportDurationMs]);

  function segmentAt(source: ReviewSource, atMs: number) {
    return source.segments?.find(segment => atMs >= segment.startedAtMs && atMs < segment.endedAtMs
      && (segment.mediaValidationStatus == null || segment.mediaValidationStatus === "valid"));
  }

  function seek(atMs: number, sourceId?: string, preserveSourcePosition = false) {
    const at = Math.max(0, Math.min(duration, Number.isFinite(atMs) ? atMs : 0));
    setCurrentMs(at);
    for (const [id, element] of media.current) {
      if (preserveSourcePosition && sourceId === id) continue;
      const source = sources.find(item => item.id === id);
      const segment = source?.segments ? segmentAt(source, at) : undefined;
      if (source?.segments && !segment) {
        element.pause();
        continue;
      }
      const offsetMs = segment?.startedAtMs ?? 0;
      const targetSeconds = Math.max(0, (at - offsetMs) / 1000);
      const seconds = element.duration ? Math.min(targetSeconds, element.duration) : targetSeconds;
      if (Math.abs(element.currentTime - seconds) > 0.35) {
        try { element.currentTime = seconds; } catch { /* wait for the source metadata */ }
      }
    }
  }

  function followPlayback(sourceId: string, action: "play" | "pause") {
    setPlaying(action === "play");
    for (const [id, element] of media.current) {
      if (id === sourceId) continue;
      if (action === "play") void element.play().catch(() => undefined);
      else element.pause();
    }
  }

  function changeRate(rate: number) {
    setPlaybackRate(rate);
    player.setPlaybackRate(rate);
  }

  function selectItem(item: ReviewItem, focus = false) {
    setSelected(item.id);
    setSelectedInterval(item.endMs != null && item.endMs > item.atMs
      ? { startMs: item.atMs, endMs: item.endMs }
      : null);
    seek(item.atMs);
    if (focus) requestAnimationFrame(() => itemButtons.current.get(item.id)?.focus());
  }

  function handleWorkspaceKeyDown(event: ReactKeyboardEvent<HTMLElement>) {
    const target = event.target;
    if (!(target instanceof HTMLElement) || target.closest(".proctor-review__separator")) return;
    const isListButton = target instanceof HTMLButtonElement && Boolean(target.closest(".proctor-review__items"));
    if (anchoringInterval && target instanceof HTMLInputElement && target.type === "range" && event.key === "Enter") {
      event.preventDefault();
      chooseIntervalPoint(currentMs);
      return;
    }
    if (target.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(target.tagName)) return;
    if (event.key === " " && !isListButton && target.tagName !== "BUTTON") {
      event.preventDefault();
      if (playing) player.pause(); else void player.play();
      setPlaying(!playing);
      return;
    }
    if (event.key === "ArrowLeft" || event.key === "ArrowRight") {
      if (target.tagName === "BUTTON") return;
      event.preventDefault();
      const delta = event.shiftKey ? 10000 : 5000;
      seek(currentMs + (event.key === "ArrowLeft" ? -delta : delta));
      return;
    }
    if ((event.key === "ArrowDown" || event.key === "ArrowUp") && (isListButton || target === event.currentTarget)) {
      if (!visibleItems.length) return;
      event.preventDefault();
      const index = visibleItems.findIndex(item => item.id === selected);
      const nextIndex = event.key === "ArrowDown"
        ? Math.min(visibleItems.length - 1, index < 0 ? 0 : index + 1)
        : Math.max(0, index < 0 ? visibleItems.length - 1 : index - 1);
      selectItem(visibleItems[nextIndex], true);
    }
  }

  async function addNote(event?: { preventDefault: () => void }) {
    event?.preventDefault();
    const text = draft.trim();
    if (!text || !onCreateNote || saving) return;
    const noteAtMs = selectedInterval?.startMs ?? currentMs;
    const request = pendingNote?.atMs === noteAtMs && pendingNote.text === text
      ? pendingNote
      : { atMs: noteAtMs, text, id: crypto.randomUUID() };
    setPendingNote(request);
    setSaving(true);
    setNoteMessage("");
    try {
      await onCreateNote(request.atMs, request.text, request.id);
      setDraft("");
      setPendingNote(null);
      setNoteMessage("Note saved.");
    } catch (error) {
      setNoteMessage(error instanceof Error ? `Could not save note: ${error.message}` : "Could not save note. Try again.");
    } finally {
      setSaving(false);
    }
  }

  useEffect(() => {
    const resize = (event: PointerEvent) => {
      if (!resizingSidebar.current) return;
      const bounds = workspace.current?.getBoundingClientRect();
      if (bounds) setSidebarWidth(Math.min(560, Math.max(270, bounds.right - event.clientX)));
    };
    const finish = () => { resizingSidebar.current = false; };
    window.addEventListener("pointermove", resize);
    window.addEventListener("pointerup", finish);
    window.addEventListener("pointercancel", finish);
    return () => {
      window.removeEventListener("pointermove", resize);
      window.removeEventListener("pointerup", finish);
      window.removeEventListener("pointercancel", finish);
    };
  }, []);

  const markerStyle = (item: ReviewItem): CSSProperties => {
    const start = Math.max(viewportStartMs, Math.min(viewportEndMs, item.atMs));
    const end = Math.max(start, Math.min(viewportEndMs, item.endMs ?? start));
    return { left: `${(start - viewportStartMs) / visibleDurationMs * 100}%`, width: `${Math.max(0.25, (end - start) / visibleDurationMs * 100)}%` };
  };
  const coverageStyle = (range: ReviewCoverage): CSSProperties => {
    const start = Math.max(viewportStartMs, Math.min(viewportEndMs, range.started_at_ms));
    const end = Math.max(start, Math.min(viewportEndMs, range.ended_at_ms));
    return { left: `${(start - viewportStartMs) / visibleDurationMs * 100}%`, width: `${Math.max(0.25, (end - start) / visibleDurationMs * 100)}%` };
  };
  const intervalStyle: CSSProperties | undefined = selectedInterval ? {
    left: `${(Math.max(viewportStartMs, Math.min(viewportEndMs, selectedInterval.startMs)) - viewportStartMs) / visibleDurationMs * 100}%`,
    width: `${Math.max(0.35, (Math.min(viewportEndMs, selectedInterval.endMs) - Math.max(viewportStartMs, selectedInterval.startMs)) / visibleDurationMs * 100)}%`,
  } : undefined;
  function anchorTimelineClick(event: SyntheticEvent<HTMLDivElement>) {
    if (!anchoringInterval) return;
    const target = event.currentTarget;
    const bounds = target.getBoundingClientRect();
    const fraction = Math.max(0, Math.min(1, ((event.nativeEvent as MouseEvent).clientX - bounds.left) / bounds.width));
    const atMs = viewportStartMs + fraction * visibleDurationMs;
    chooseIntervalPoint(atMs);
  }

  function chooseIntervalPoint(atMs: number) {
    seek(atMs);
    if (intervalStart === null) {
      setIntervalStart(atMs);
      setSelectedInterval(null);
      setNoteMessage("Interval start selected. Choose an end point on the timeline, then press Enter again.");
    } else {
      setSelectedInterval({ startMs: Math.min(intervalStart, atMs), endMs: Math.max(intervalStart, atMs) });
      setIntervalStart(null);
      setAnchoringInterval(false);
      setNoteMessage("Timeline interval selected. The new note will be anchored at its start.");
    }
  }

  return <section ref={workspace} className="proctor-review" aria-label="Recording review workspace" tabIndex={0}
    onKeyDown={handleWorkspaceKeyDown} style={{ "--proctor-sidebar-width": `${sidebarWidth}px` } as CSSProperties}>
    <div className="proctor-review__main">
      <div className="proctor-review__media" style={{ "--proctor-sources": Math.max(1, Math.min(3, sources.length)) } as CSSProperties}>
        {activeSources.map(source => {
          const activeSegment = source.segments ? segmentAt(source, currentMs) : undefined;
          const activeUrl = source.segments ? activeSegment?.url : source.url;
          if (!activeUrl) return <figure className="proctor-review__source" key={source.id}>
            <p className="proctor-review__empty" role="status">{source.segments?.some(segment => currentMs >= segment.startedAtMs && currentMs < segment.endedAtMs && segment.mediaValidationStatus === "pending")
              ? "Media validation is pending for this interval."
              : source.segments?.some(segment => currentMs >= segment.startedAtMs && currentMs < segment.endedAtMs && segment.mediaValidationStatus === "invalid")
              ? "Media validation failed for this interval."
              : source.segments?.some(segment => currentMs >= segment.startedAtMs && currentMs < segment.endedAtMs && segment.mediaValidationStatus === "unavailable")
                ? "Media is unavailable for this interval."
                : source.segments?.length ? "Evidence gap or unavailable source at this time." : "No playable source is available."}</p>
            <figcaption>{source.label}<span>{source.kind}</span></figcaption>
          </figure>;
          const common = {
            src: activeUrl,
            controls: true,
            preload: "metadata" as const,
            "aria-label": source.label,
            onLoadedMetadata: (event: SyntheticEvent<HTMLMediaElement>) => {
              if (!activeSegment) return;
              const offsetSeconds = Math.max(0, (currentMs - activeSegment.startedAtMs) / 1000);
              try { event.currentTarget.currentTime = Math.min(offsetSeconds, event.currentTarget.duration || offsetSeconds); } catch { /* metadata can settle asynchronously */ }
            },
            onTimeUpdate: (event: SyntheticEvent<HTMLMediaElement>) => {
              if (source.id === primaryId) seek(activeSegment
                ? activeSegment.startedAtMs + event.currentTarget.currentTime * 1000
                : event.currentTarget.currentTime * 1000, source.id, true);
            },
            onEnded: () => {
              if (!activeSegment || !source.segments) return;
              const next = source.segments.find(segment => segment.startedAtMs >= activeSegment.endedAtMs);
              if (next) seek(next.startedAtMs);
            },
            onPlay: () => followPlayback(source.id, "play" as const),
            onPause: () => followPlayback(source.id, "pause" as const),
            onRateChange: (event: SyntheticEvent<HTMLMediaElement>) => {
              if (event.currentTarget.playbackRate !== playbackRate) changeRate(event.currentTarget.playbackRate);
            },
          };
          const ref = (node: HTMLMediaElement | null) => {
            if (node) { media.current.set(source.id, node); node.playbackRate = playbackRate; }
            else media.current.delete(source.id);
          };
          return <figure className="proctor-review__source" key={source.id}>
            {source.kind === "camera" || source.kind === "display" || source.kind === "video"
              ? <video {...common} ref={ref} />
              : <audio {...common} ref={ref} />}
            <figcaption>{source.label}<span>{source.kind}{activeSegment?.mediaValidationStatus === "pending" ? " · validation pending" : ""}{activeSegment?.integrityVerification?.whole_object_sha256 === "client_declared" ? " · whole-file SHA-256 client-declared; multipart part checks confirmed" : activeSegment?.integrityVerification?.whole_object_sha256 === "provider_verified" ? " · whole-file SHA-256 provider-verified" : ""}</span></figcaption>
          </figure>;
        })}
        {activeSources.length === 0 && <p className="proctor-review__empty">Select a source to review its media.</p>}
      </div>
      <div className="proctor-review__source-select" role="group" aria-label="Recording sources">
        {sources.map(source => <label key={source.id}><input type="checkbox" checked={selectedSources.has(source.id)}
          onChange={event => setSelectedSources(current => {
            const next = new Set(current);
            if (event.target.checked) next.add(source.id); else next.delete(source.id);
            return next;
          })} />{source.label}</label>)}
      </div>
      <div className="proctor-review__transport" aria-label="Playback controls">
        <button type="button" onClick={() => seek(currentMs - 5000)} aria-label="Back five seconds">−5s</button>
        <button type="button" onClick={() => { if (playing) player.pause(); else void player.play(); setPlaying(!playing); }} aria-label={playing ? "Pause playback" : "Play playback"}>
          {playing ? "Pause" : "Play"}
        </button>
        <button type="button" onClick={() => seek(currentMs + 5000)} aria-label="Forward five seconds">+5s</button>
        <label className="proctor-review__rate">Speed <select value={playbackRate} onChange={event => changeRate(Number(event.target.value))} aria-label="Playback speed">
          {[0.5, 0.75, 1, 1.25, 1.5, 2].map(rate => <option key={rate} value={rate}>{rate}×</option>)}
        </select></label>
        <output aria-live="off">{timecode(currentMs)} <span>/ {timecode(duration)}</span></output>
      </div>
      <div className="proctor-review__timeline" aria-label="Evidence timeline">
        <div className="proctor-review__legend" aria-label="Timeline legend">
          <span><i className="is-note" />Human note</span><span><i className="is-finding" />Automated finding</span>
          <span><i className="is-technical" />Technical event</span><span><i className="is-transcript" />Transcript</span>
          <span><i className="is-captured" />Captured</span><span><i className="is-gap" />Gap</span><span><i className="is-unavailable" />Unavailable</span>
        </div>
        <div className="proctor-review__timeline-controls">
          <button type="button" className={anchoringInterval ? "is-active" : ""} aria-pressed={anchoringInterval}
            onClick={() => { setAnchoringInterval(value => !value); setIntervalStart(null); setSelectedInterval(null); setNoteMessage(anchoringInterval ? "" : "Choose the start and end of a note interval on the timeline."); }}>
            {anchoringInterval ? "Cancel interval" : "Mark note interval"}
          </button>
          <label>Zoom <select value={zoom} onChange={event => setZoom(Number(event.target.value))} aria-label="Timeline zoom">
            {[1, 2, 4, 8, 16].map(level => <option key={level} value={level}>{level}×</option>)}
          </select></label>
          <button type="button" onClick={() => setViewportStartMs(start => Math.max(0, start - viewportDurationMs * 0.8))} aria-label="Pan timeline earlier">Earlier</button>
          <button type="button" onClick={() => setViewportStartMs(start => Math.min(Math.max(0, timelineMax - viewportDurationMs), start + viewportDurationMs * 0.8))} aria-label="Pan timeline later">Later</button>
        </div>
        <div className="proctor-review__ruler" aria-hidden="true"><span>{timecode(viewportStartMs)}</span><span>{timecode(viewportStartMs + visibleDurationMs / 2)}</span><span>{timecode(viewportEndMs)}</span></div>
        {sources.map(source => <div className="proctor-review__track" key={source.id}>
          <span title={source.label}>{source.label}</span>
          <div className={`proctor-review__trackwrap ${anchoringInterval ? "is-anchoring" : ""}`} onClick={anchorTimelineClick}>
            <input type="range" className="proctor-review__trackline" min={viewportStartMs} max={viewportEndMs} step={100}
              value={Math.min(Math.max(currentMs, viewportStartMs), viewportEndMs)} onChange={event => seek(Number(event.target.value), source.id)}
              aria-label={`Seek ${source.label} timeline`} aria-valuetext={`${timecode(currentMs)} of ${timecode(duration)}`} />
            <div className="proctor-review__markers" aria-hidden="true">
              {intervalStyle && <span className="proctor-review__selected-interval" style={intervalStyle} />}
              {anchoringInterval && intervalStart !== null && <span className="proctor-review__interval-start" style={{ left: `${Math.max(0, Math.min(100, (intervalStart - viewportStartMs) / visibleDurationMs * 100))}%` }} />}
              {source.coverage?.map((range, index) => <span key={`${range.state}-${range.started_at_ms}-${index}`} className={`proctor-review__coverage is-${range.state}`} style={coverageStyle(range)} title={`${range.state}: ${timecode(range.started_at_ms)}–${timecode(range.ended_at_ms)}`} />)}
              {allItems.filter(item => !item.sourceId || item.sourceId === source.id).map(item => <i key={item.id} className={`is-${item.type} ${item.endMs != null ? "is-span" : "is-point"} ${selected === item.id ? "is-selected" : ""}`} style={markerStyle(item)} />)}
              <b style={{ left: `${Math.max(0, Math.min(100, (currentMs - viewportStartMs) / visibleDurationMs * 100))}%` }} />
            </div>
          </div>
        </div>)}
        {sources.length === 0 && <div className="proctor-review__track"><span>Events</span><div className={`proctor-review__trackwrap ${anchoringInterval ? "is-anchoring" : ""}`} onClick={anchorTimelineClick}>
          <input type="range" className="proctor-review__trackline" min={viewportStartMs} max={viewportEndMs} step={100} value={Math.min(Math.max(currentMs, viewportStartMs), viewportEndMs)} onChange={event => seek(Number(event.target.value))} aria-label="Seek evidence timeline" />
          <div className="proctor-review__markers" aria-hidden="true">{intervalStyle && <span className="proctor-review__selected-interval" style={intervalStyle} />}{anchoringInterval && intervalStart !== null && <span className="proctor-review__interval-start" style={{ left: `${Math.max(0, Math.min(100, (intervalStart - viewportStartMs) / visibleDurationMs * 100))}%` }} />}{allItems.map(item => <i key={item.id} className={`is-${item.type} ${item.endMs != null ? "is-span" : "is-point"} ${selected === item.id ? "is-selected" : ""}`} style={markerStyle(item)} />)}<b style={{ left: `${Math.max(0, Math.min(100, (currentMs - viewportStartMs) / visibleDurationMs * 100))}%` }} /></div>
        </div></div>}
        <p className="proctor-review__help" aria-live={anchoringInterval ? "polite" : undefined}>{anchoringInterval ? "Click the timeline twice to choose the interval, or focus a timeline slider and press Enter at each endpoint." : "Keyboard: Space to play or pause; ←/→ seek 5 seconds; Shift + ←/→ seek 10 seconds; ↑/↓ select the previous or next review item."}</p>
      </div>
    </div>
    <div className="proctor-review__separator" role="separator" aria-orientation="vertical" aria-label="Resize review sidebar"
      aria-valuemin={270} aria-valuemax={560} aria-valuenow={sidebarWidth} tabIndex={0}
      onPointerDown={() => { resizingSidebar.current = true; }}
      onKeyDown={event => {
        if (event.key === "ArrowLeft") setSidebarWidth(width => Math.min(560, width + 20));
        if (event.key === "ArrowRight") setSidebarWidth(width => Math.max(270, width - 20));
      }} />
    <aside className="proctor-review__sidebar" aria-label="Review notes and events">
      <header><h2>Review log</h2><label>Show <select value={filter} onChange={event => setFilter(event.target.value)} aria-label="Filter review items">
        <option value="all">All items</option><option value="note">Notes</option><option value="finding">Findings</option><option value="technical">Technical</option><option value="transcript">Transcript</option>
      </select></label><label>Source <select value={sourceFilter} onChange={event => setSourceFilter(event.target.value)} aria-label="Filter by source">
        <option value="all">All sources</option>{sourceOptions.map(source => <option value={source} key={source}>{source}</option>)}
      </select></label></header>
      <ol className="proctor-review__items" aria-label={`${visibleItems.length} review items`}>
        {visibleItems.map(item => <li key={item.id}>
          <button type="button" ref={node => { if (node) itemButtons.current.set(item.id, node); else itemButtons.current.delete(item.id); }}
            className={selected === item.id ? "is-selected" : ""} aria-pressed={selected === item.id} onClick={() => selectItem(item)}>
            <span className={`proctor-review__kind is-${item.type}`}>{item.type === "finding" ? "Automated finding" : item.type === "transcript" ? "Automated transcript" : item.type === "note" ? "Human note" : "Technical event"}</span><time dateTime={`PT${Math.max(0, item.atMs) / 1000}S`}>{timecode(item.atMs)}</time>
            <strong>{item.title}</strong>{(item.sourceId || item.detail) && <small>{[item.sourceId, item.detail].filter(Boolean).join(" · ")}</small>}
          </button>
        </li>)}
        {visibleItems.length === 0 && <li className="proctor-review__empty">No review items match this filter.</li>}
      </ol>
      {onCreateNote && <form className="proctor-review__note" onSubmit={addNote}>
        <label htmlFor={noteId}>Add a note at <output>{timecode(selectedInterval?.startMs ?? currentMs)}</output>{selectedInterval && <small className="proctor-review__interval-label">Selected interval {timecode(selectedInterval.startMs)}–{timecode(selectedInterval.endMs)}</small>}</label>
        <textarea id={noteId} value={draft} onChange={event => { setDraft(event.target.value); setNoteMessage(""); }} onKeyDown={event => {
          if ((event.ctrlKey || event.metaKey) && event.key === "Enter") void addNote(event);
        }} maxLength={2000} rows={3} placeholder="Describe what you observed…" aria-describedby={`${noteId}-help`} />
        <div id={`${noteId}-help`} className="proctor-review__note-meta"><span>{draft.length}/2000 · Ctrl/⌘+Enter to save</span>
          <button type="submit" disabled={!draft.trim() || saving}>{saving ? "Saving…" : "Save note"}</button>
        </div>
        <p className="proctor-review__status" aria-live="polite" role="status">{noteMessage}</p>
      </form>}
      {selectedItem && <p className="proctor-review__selection" aria-live="polite">Selected {selectedItem.type} at {timecode(selectedItem.atMs)}</p>}
    </aside>
  </section>;
}
