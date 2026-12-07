"use client";

import { Button, Text, TextArea } from "@gravity-ui/uikit";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { CSSProperties, ReactNode } from "react";
import { analysisResultsToItems, type ReviewFinding, type ReviewTranscript } from "./analysis-review.js";
import type { ReviewCoverage } from "./index.js";
import { RecordingMedia } from "./recording-media.js";
import { defaultTranslate, type Translate } from "./recording-messages.js";
import { groupRecordingTracks, signedRecordingUrl, type RecordingObject, type RecordingTrack } from "./recording-playlist.js";
import { styles } from "./recording-style.js";
import { ProctoringReviewTimeline } from "./recording-timeline.js";
import { technicalEventsToItems, type ReviewTechnicalEvent } from "./technical-events.js";

export type RecordingReviewData = {
  objects: RecordingObject[];
  coverage: ReviewCoverage[];
  annotations: { annotation_id: string; at_ms: number; ended_at_ms?: number | null; text: string }[];
  transcripts: ReviewTranscript[];
  findings: ReviewFinding[];
  technical_events: ReviewTechnicalEvent[];
};

export type RecordingReviewNote = { annotation_id: string; at_ms: number; ended_at_ms?: number; text: string };
export type RecordingReviewContestMarker = { id: string; at: number; title: string; kind: "contest" | "contest-start" };

export type RecordingReviewPlayerProps = {
  data: RecordingReviewData;
  onRefresh: () => Promise<RecordingReviewData>;
  onCreateNote?: (note: RecordingReviewNote) => Promise<void>;
  onPosition?: (positionMs: number) => void;
  initialPosition?: number;
  seekTarget?: { position: number };
  translate?: Translate;
  sourceLabel?: (sourceId: string) => string;
  contestMarkers?: RecordingReviewContestMarker[];
  score?: { at: number; value: number }[];
  contestPanel?: ReactNode;
  onContestOpen?: () => void;
};

function formatPosition(position: number) {
  const seconds = Math.max(0, Math.floor(position / 1000));
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
}

function unavailable(track: RecordingTrack, position: number) {
  const inRange = (range: { started_at_ms: number; ended_at_ms: number }) =>
    range.started_at_ms <= position && position < range.ended_at_ms;
  const object = track.objects.find(inRange);
  const range = track.ranges.find(inRange);
  if (object?.media_validation_status === "invalid") return "invalid";
  if (object?.media_validation_status === "pending" || range?.state === "pending") return "pending";
  if (object?.media_validation_status === "unavailable" || range?.state === "unavailable") return "unavailable";
  return range?.state === "gap" ? "gap" : "noEvidence";
}

export function RecordingReviewPlayer({
  data, onRefresh, onCreateNote, onPosition, initialPosition = 0, seekTarget,
  translate: t = defaultTranslate, sourceLabel = id => id,
  contestMarkers = [], score = [], contestPanel, onContestOpen,
}: RecordingReviewPlayerProps) {
  const tracks = useMemo(() => groupRecordingTracks(data.objects, data.coverage), [data.objects, data.coverage]);
  const duration = useMemo(() => tracks.reduce((max, track) =>
    [...track.objects, ...track.ranges].reduce((end, item) => Math.max(end, item.ended_at_ms), max), 0), [tracks]);
  const first = useRef(Math.max(0, Math.min(duration, Number.isFinite(initialPosition) ? initialPosition : 0)));
  const [position, setPosition] = useState(first.current);
  const positionRef = useRef(first.current);
  const [seekVersion, setSeekVersion] = useState(0);
  const [playing, setPlaying] = useState(false);
  const [rate, setRate] = useState(1);
  const [muted, setMuted] = useState(false);
  const [hidden, setHidden] = useState<Set<string>>(() => new Set());
  const [primary, setPrimary] = useState("");
  const [tab, setTab] = useState<"sources" | "reports" | "contest">("reports");
  const [inspectorOpen, setInspectorOpen] = useState(false);
  const [filter, setFilter] = useState("all");
  const [selected, setSelected] = useState("");
  const [ready, setReady] = useState<Record<string, boolean>>({});
  const [failures, setFailures] = useState<Record<string, string>>({});
  const media = useRef(new Map<string, HTMLMediaElement>());
  const currentData = useRef(data);
  currentData.current = data;
  const refreshRef = useRef(onRefresh);
  refreshRef.current = onRefresh;
  const [draft, setDraft] = useState<{ at: number; end?: number; id: string; text: string }>();
  const [saving, setSaving] = useState(false);
  const [message, setMessage] = useState("");
  const [refreshError, setRefreshError] = useState(false);

  const seek = useCallback((next: number) => {
    if (!Number.isFinite(next)) return;
    positionRef.current = Math.min(duration, Math.max(0, next));
    setPosition(positionRef.current);
    setReady({});
    setFailures({});
    setSeekVersion(version => version + 1);
  }, [duration]);
  const appliedSeek = useRef<typeof seekTarget>(undefined);
  useEffect(() => {
    if (seekTarget && appliedSeek.current !== seekTarget) {
      appliedSeek.current = seekTarget;
      seek(seekTarget.position);
    }
  }, [seekTarget, seek]);
  const reportPosition = useRef(onPosition);
  reportPosition.current = onPosition;
  useEffect(() => { reportPosition.current?.(position); }, [position]);

  const active = tracks.filter(track => !hidden.has(track.id));
  const videos = active.filter(track => track.video);
  const selectedVideo = videos.find(track => track.id === primary)?.id ?? videos[0]?.id;
  const runs = active.map(track => ({
    track,
    run: track.runs.find(run => position >= run.start && position < run.end),
  }));
  const activeRuns = runs.filter(item => item.run);
  const readyKey = (id: string, runId: string) => `${id}:${runId}:${seekVersion}`;
  const activeKey = activeRuns.map(({ track, run }) => readyKey(track.id, run!.id)).join(" ");
  const buffering = activeRuns.some(({ track, run }) => {
    const key = readyKey(track.id, run!.id);
    return !ready[key] && !failures[key];
  });
  const advancing = playing && !buffering;

  useEffect(() => {
    const elements = [...media.current.values()];
    for (const element of elements) {
      element.playbackRate = rate;
      if (advancing) void element.play().catch(error => {
        if (error instanceof DOMException && error.name === "NotAllowedError") setPlaying(false);
      });
      else element.pause();
    }
    if (!advancing) return;
    let frame = 0;
    let last = performance.now();
    const tick = (now: number) => {
      const remaining = duration - positionRef.current;
      if (remaining <= 0) {
        setPlaying(false);
        return;
      }
      const blocked = elements.some(element => !element.paused && (element.seeking || element.readyState < 3) && !element.ended);
      if (!blocked) {
        positionRef.current = Math.min(duration, positionRef.current + Math.min(100, now - last) * rate);
        setPosition(positionRef.current);
      }
      last = now;
      frame = requestAnimationFrame(tick);
    };
    frame = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(frame);
  }, [advancing, activeKey, duration, rate]);

  useEffect(() => {
    for (const { track, run } of activeRuns) {
      const node = media.current.get(track.id);
      if (!node || !run || node.seeking || node.readyState < 2) continue;
      const seconds = Math.max(0, (position - run.start) / 1000);
      if (Math.abs(node.currentTime - seconds) > 0.25) node.currentTime = Math.min(node.duration || seconds, seconds);
    }
  });

  const reload = useCallback(async () => {
    try {
      const next = await refreshRef.current();
      setRefreshError(false);
      return next;
    } catch (error) {
      setRefreshError(true);
      throw error;
    }
  }, []);

  useEffect(() => {
    const expiries = data.objects.flatMap(item => item.url && item.expires_at ? [item.expires_at * 1000] : []);
    const due = expiries.reduce((min, expiry) => Math.min(min, expiry - 30_000), Date.now() + 240_000);
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout>;
    const visible = () => {
      clearTimeout(timer);
      if (document.visibilityState !== "visible") return;
      void reload().catch(() => {
        if (!cancelled) timer = setTimeout(visible, 15_000);
      });
    };
    timer = setTimeout(visible, Math.max(5_000, due - Date.now()));
    document.addEventListener("visibilitychange", visible);
    return () => {
      cancelled = true;
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", visible);
    };
  }, [data, reload]);

  const resolve = async (objectId: string, force: boolean) => {
    const current = currentData.current.objects.find(object => object.object_id === objectId);
    const needsRefresh = force || !current?.url || (current.expires_at != null && current.expires_at * 1000 <= Date.now() + 5000);
    const latest = needsRefresh ? (await reload()).objects.find(object => object.object_id === objectId) : current;
    if (!latest?.url || latest.media_validation_status !== "valid") throw new Error("Recording object is unavailable");
    return signedRecordingUrl(latest.url);
  };

  const events = useMemo(() => [
    ...data.annotations.map(note => ({ id: note.annotation_id, atMs: note.at_ms,
      type: "comment" as const, title: note.text, detail: note.ended_at_ms == null ? undefined : formatPosition(note.ended_at_ms) })),
    ...analysisResultsToItems(data.transcripts, data.findings),
    ...technicalEventsToItems(data.technical_events),
  ].sort((a, b) => a.atMs - b.atMs), [data]);
  const timelineTracks = useMemo(() => tracks.map(track => ({
    id: track.id, label: sourceLabel(track.id),
    ranges: track.runs.map(run => ({ start: run.start, end: run.end })),
    gaps: track.ranges.filter(range => range.state === "gap")
      .map(range => ({ start: range.started_at_ms, end: range.ended_at_ms })),
  })), [tracks, sourceLabel]);

  async function saveNote() {
    if (!draft || !onCreateNote || !draft.text.trim() || saving) return;
    setSaving(true);
    try {
      await onCreateNote({ annotation_id: draft.id, at_ms: draft.at, text: draft.text.trim(),
        ...(draft.end == null ? {} : { ended_at_ms: draft.end }) });
      setDraft(undefined);
      setMessage(t("noteSaved"));
      void reload().catch(() => {});
    } catch {
      setMessage(t("noteError"));
    } finally {
      setSaving(false);
    }
  }

  function togglePlayback() {
    if (playing) {
      setPlaying(false);
      return;
    }
    if (positionRef.current >= duration) seek(0);
    if (!buffering) for (const element of media.current.values()) void element.play().catch(() => {});
    setPlaying(true);
  }

  return <section className={styles.workspace} data-inspector-open={inspectorOpen} aria-label={t("recording")}>
    <div className={styles.mediaStage}>
      <div className={styles.mediaDeck} data-multiple={videos.length > 1}
        style={{ "--preview-count": Math.max(1, videos.length - 1) } as CSSProperties}>
        {runs.map(({ track, run }) => {
          const key = run ? readyKey(track.id, run.id) : "";
          const failure = failures[key];
          const label = sourceLabel(track.id);
          return <div key={track.id} className={track.video ? styles.videoTile : styles.audioTile}
            data-primary={track.id === selectedVideo}>
            {run && !failure ? <RecordingMedia run={run} seekVersion={seekVersion} label={label}
              video={track.video} muted={track.video || muted} position={() => positionRef.current}
              resolve={resolve} register={node => {
                if (node) media.current.set(track.id, node); else media.current.delete(track.id);
              }}
              onReady={value => setReady(previous => previous[key] === value ? previous : { ...previous, [key]: value })}
              onFailure={unsupported => setFailures(previous => ({ ...previous, [key]: unsupported ? "unsupported" : "unavailable" }))} />
              : track.video && <span className={styles.stageMessage} role="status">{t(failure ?? unavailable(track, position))}</span>}
            {track.video && <div className={styles.videoCaption}>
              <span>{label}</span>
              {track.id !== selectedVideo && <Button size="s" view="flat" onClick={() => setPrimary(track.id)}>{t("primary")}</Button>}
            </div>}
          </div>;
        })}
        {!videos.length && <div className={styles.stageMessage}>{t("noEvidence")}</div>}
      </div>
      {(refreshError || Object.values(failures).includes("unsupported")) &&
        <p className={styles.stageStatus} role="alert">{t(refreshError ? "unavailable" : "unsupported")}</p>}
    </div>
    <aside className={styles.inspector} data-open={inspectorOpen}>
      <div className={styles.inspectorHeader}>
        {(["sources", "reports", ...(onContestOpen || contestPanel ? ["contest"] : [])] as const).map(value =>
          <Button key={value} view={tab === value ? "normal" : "flat"} onClick={() => {
            if (value === "contest") onContestOpen?.();
            setTab(value === "sources" || value === "contest" ? value : "reports");
          }}>{t(value)}</Button>)}
      </div>
      <div className={styles.inspectorContent}>
        {tab === "sources" ? <ul className={styles.streamList}>
          {tracks.map(track => <li key={track.id} className={styles.streamRow}>
            <span>{sourceLabel(track.id)}</span>
            <Button size="s" view="flat" onClick={() => setHidden(previous => {
              const next = new Set(previous);
              if (next.has(track.id)) next.delete(track.id); else next.add(track.id);
              return next;
            })}>{t(hidden.has(track.id) ? "show" : "hide")}</Button>
          </li>)}
        </ul> : tab === "contest" ? contestPanel ?? <ul className={styles.reportList}>
          {contestMarkers.map(marker => <li className={styles.streamRow} key={marker.id}>
            <Button view="flat" onClick={() => seek(marker.at)}>{formatPosition(marker.at)} · {marker.title}</Button>
          </li>)}
        </ul> : <>
          <div className={styles.streamRow}>
            {["all", "comment", "finding", "technical", "transcript"].map(kind =>
              <Button key={kind} size="s" view={filter === kind ? "normal" : "flat"} onClick={() => setFilter(kind)}>{t(kind)}</Button>)}
          </div>
          {onCreateNote && <div className={styles.composer}>
            {draft ? <>
              <TextArea controlProps={{ "aria-label": t("noteLabel"), maxLength: 2000 }} value={draft.text}
                onUpdate={text => setDraft({ ...draft, text })} />
              <div className={styles.composerActions}>
                <span>{formatPosition(draft.at)}{draft.end == null ? "" : `–${formatPosition(draft.end)}`}</span>
                <Button size="s" onClick={() => setDraft({ ...draft, end: Math.max(draft.at, Math.round(position)) })}>{t("range")}</Button>
                <Button size="s" disabled={saving || !draft.text.trim()} onClick={() => void saveNote()}>{t("save")}</Button>
                <Button size="s" view="flat" disabled={saving} onClick={() => setDraft(undefined)}>{t("cancel")}</Button>
              </div>
            </> : <Button onClick={() => {
              setMessage("");
              setDraft({ at: Math.round(position), text: "", id: crypto.randomUUID() });
            }}>{t("note")}</Button>}
          </div>}
          {message && <p className={styles.panelNote} role="status">{message}</p>}
          <ul className={styles.reportList}>
            {events.filter(item => filter === "all" || filter === item.type).map(item => <li key={item.id}
              className={styles.reportCard} data-current={selected === item.id}>
              <Button width="max" view="flat" className={styles.reportRow} onClick={() => { setSelected(item.id); seek(item.atMs); }}>
                <span className={styles.reportCopy}>
                  <span className={styles.reportByline}><span>{t(item.type)}</span><span>{formatPosition(item.atMs)}</span></span>
                  <span className={styles.reportText}>{item.title}</span>
                  {item.detail && <span className={styles.reportMeta}>{item.detail}</span>}
                </span>
              </Button>
            </li>)}
          </ul>
          {!events.length && <Text as="p" className={styles.panelNote}>{t("noReports")}</Text>}
        </>}
      </div>
    </aside>
    <ProctoringReviewTimeline t={t} duration={duration} position={position} tracks={timelineTracks}
      markers={events.map(item => ({ id: item.id, at: item.atMs, title: item.title, kind: item.type === "comment" ? "mark" : "event" }))}
      contestMarkers={contestMarkers} score={score} playing={playing} buffering={buffering}
      ready={duration > 0 && tracks.some(track => track.runs.length > 0)}
      onPlay={togglePlayback} onSeek={seek} onReload={() => void reload().then(() => {
        if (Object.keys(failures).length) seek(positionRef.current);
      }).catch(() => {})}
      status={<>
        <Button size="s" view="flat" selected={muted} onClick={() => setMuted(value => !value)}>{t("sound")}</Button>
        <select aria-label={t("speed")} value={rate} onChange={event => setRate(Number(event.currentTarget.value))}>
          {[0.5, 1, 1.5, 2].map(value => <option key={value} value={value}>{value}×</option>)}
        </select>
      </>}
      mobilePanel={<Button size="s" view="flat" selected={inspectorOpen} onClick={() => setInspectorOpen(open => !open)}>{t("reports")}</Button>} />
  </section>;
}
