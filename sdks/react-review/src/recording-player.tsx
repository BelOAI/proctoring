"use client";

import { ArrowsExpand, ChartLine, CircleExclamation, Comment, FileText, Sliders, Volume, VolumeXmark, Xmark } from "@gravity-ui/icons";
import { Button, Icon, Select, Switch, Tab, TabList, TabPanel, TabProvider, Text, TextArea } from "@gravity-ui/uikit";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { CSSProperties, KeyboardEvent, ReactNode } from "react";
import { analysisResultsToItems, type ReviewFinding, type ReviewTranscript } from "./analysis-review.js";
import type { ReviewCoverage } from "./index.js";
import { RecordingMedia } from "./recording-media.js";
import type { RecordingReviewDataSource, RecordingReviewEntry, RecordingReviewSourceData } from "./recording-data-source.js";
import { defaultTranslate, type Translate } from "./recording-messages.js";
import { groupRecordingTracks, signedRecordingUrl, type RecordingObject, type RecordingTrack, type ServerPlaylist } from "./recording-playlist.js";
import { styles } from "./recording-style.js";
import { ProctoringReviewTimeline } from "./recording-timeline.js";
import { technicalEventsToItems, type ReviewTechnicalEvent } from "./technical-events.js";

export type { RecordingReviewDataSource, RecordingReviewEntry, RecordingReviewSeries, RecordingReviewSourceData } from "./recording-data-source.js";

export { translatePlaybackStatus as russianPlaybackStatus } from "./recording-messages.js";

export type RecordingReviewData = {
  metadataPending?: boolean;
  objects: RecordingObject[];
  playlists: ServerPlaylist[];
  interval?: { startMs: number; endMs: number };
  duration_ms?: number;
  recovery?: { id: number; start_ms: number; end_ms: number; source_id: string; detector: string;
    result: { status: string; count?: number; rule_ids?: number[]; partial?: boolean; reason?: string } | null }[];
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
  onRefresh: (positionMs: number, signal?: AbortSignal) => Promise<RecordingReviewData>;
  onCreateNote?: (note: RecordingReviewNote) => Promise<void>;
  onPosition?: (positionMs: number) => void;
  initialPosition?: number;
  seekTarget?: { position: number };
  translate?: Translate;
  sourceLabel?: (sourceId: string) => string;
  contestMarkers?: RecordingReviewContestMarker[];
  score?: { at: number; value: number }[];
  dataSources?: readonly RecordingReviewDataSource[];
  contestPanel?: ReactNode;
  onContestOpen?: () => void;
};

const emptySources: readonly RecordingReviewDataSource[] = [];
const reportIcons = { event: ChartLine, gap: CircleExclamation, mark: Comment, transcript: FileText };

function ReportCard({ entry, selected, onSelect }: {
  entry: RecordingReviewEntry & { icon?: keyof typeof reportIcons };
  selected: boolean;
  onSelect: () => void;
}) {
  const kind = entry.icon ?? (entry.kind === "anchor" ? "event" : entry.kind) ?? "event";
  const time = formatPosition(entry.at) + (entry.endedAt == null ? "" : `–${formatPosition(entry.endedAt)}`);
  return <li className={styles.reportCard} data-kind={kind} data-current={selected}>
    <Button width="max" view="flat" className={styles.reportRow} aria-current={selected ? "time" : undefined}
      onClick={onSelect}>
      <span className={styles.reportRowContent}>
        <span className={styles.reportIcon} aria-hidden="true"><Icon data={reportIcons[kind]} size={14} /></span>
        <span className={styles.reportCopy}>
          <span className={styles.reportByline}>
            <span className={styles.reportAttribution}>{entry.attribution}</span>
            <span className={styles.reportTime}>{time}</span>
          </span>
          <span className={styles.reportText}>{entry.title}</span>
          {entry.detail && <span className={styles.reportMeta}>{entry.detail}</span>}
        </span>
      </span>
    </Button>
  </li>;
}

type SourceResult = { status: "ready"; data: RecordingReviewSourceData } | { status: "loading" | "error" };

function SourceLoader({ source, update }: {
  source: RecordingReviewDataSource;
  update: (source: RecordingReviewDataSource, result: SourceResult) => void;
}) {
  useEffect(() => {
    if (!source.load) return;
    const controller = new AbortController();
    update(source, { status: "loading" });
    void Promise.resolve().then(() => source.load?.(controller.signal)).then(data => {
      if (data && !controller.signal.aborted) update(source, { status: "ready", data });
    }, () => {
      if (!controller.signal.aborted) update(source, { status: "error" });
    });
    return () => controller.abort();
  }, [source, update]);
  return null;
}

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
  contestMarkers = [], score = [], dataSources = emptySources, contestPanel, onContestOpen,
}: RecordingReviewPlayerProps) {
  const tracks = useMemo(() => groupRecordingTracks(data.objects, data.coverage, data.playlists), [data.objects, data.coverage, data.playlists]);
  const duration = useMemo(() => tracks.reduce((max, track) =>
    [...track.objects, ...track.ranges].reduce((end, item) => Math.max(end, item.ended_at_ms), max), data.duration_ms ?? 0), [tracks, data.duration_ms]);
  const first = useRef(Math.max(0, Math.min(duration, Number.isFinite(initialPosition) ? initialPosition : 0)));
  const [position, setPosition] = useState(first.current);
  const positionRef = useRef(first.current);
  const [seekVersion, setSeekVersion] = useState(0);
  const [playing, setPlaying] = useState(false);
  const [rate, setRate] = useState(1);
  const [muted, setMuted] = useState(false);
  const [hidden, setHidden] = useState<Set<string>>(() => new Set());
  const [primary, setPrimary] = useState("");
  const [tab, setTab] = useState("reports");
  const [openedSources, setOpenedSources] = useState<Set<string>>(() => new Set());
  const [sourceResults, setSourceResults] = useState(new Map<string, { source: RecordingReviewDataSource; result: SourceResult }>());
  const updateSource = useCallback((source: RecordingReviewDataSource, result: SourceResult) => {
    setSourceResults(previous => new Map(previous).set(source.id, { source, result }));
  }, []);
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

  const [denied, setDenied] = useState(false);
  const refresh = useRef<{ controller: AbortController; promise: Promise<RecordingReviewData> } | null>(null);
  const cancelRefresh = useCallback(() => {
    refresh.current?.controller.abort();
    refresh.current = null;
  }, []);
  useEffect(() => cancelRefresh, [cancelRefresh]);
  function revoke(error: unknown) {
    const status = (error as { status?: number } | null)?.status;
    if (status !== 401 && status !== 403) return false;
    cancelRefresh();
    for (const element of media.current.values()) element.pause();
    setPlaying(false);
    setDenied(true);
    return true;
  }

  const seek = useCallback((next: number) => {
    if (!Number.isFinite(next)) return;
    cancelRefresh();
    for (const element of media.current.values()) element.pause();
    setRefreshError(false);
    positionRef.current = Math.min(duration, Math.max(0, next));
    setPosition(positionRef.current);
    setReady({});
    setFailures({});
    setSeekVersion(version => version + 1);
  }, [duration, cancelRefresh]);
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
    return !ready[key];
  });
  const outside = Boolean(data.interval && (position < data.interval.startMs ||
    (position >= data.interval.endMs && position < duration)));
  const advancing = playing && !buffering && !outside && !denied;
  const failed = activeRuns.filter(({ track, run }) => failures[readyKey(track.id, run!.id)]);

  useEffect(() => {
    const elements = [...media.current.values()];
    for (const element of elements) {
      element.playbackRate = rate;
      if (advancing) void element.play().catch(error => {
        if (error instanceof DOMException && error.name === "NotAllowedError" && element.isConnected) setPlaying(false);
      });
      else element.pause();
    }
    if (!advancing) return;
    let frame = 0;
    // A frame can be timestamped before this effect starts. Mixing the two
    // clocks can rewind into the previous run when playback resumes at a cut.
    let last: number | undefined;
    const tick = (now: number) => {
      const remaining = duration - positionRef.current;
      if (remaining <= 0) {
        setPlaying(false);
        return;
      }
      const blocked = elements.some(element => !element.ended && (element.paused || element.seeking || element.readyState < 3));
      if (!blocked && last !== undefined && now > last) {
        positionRef.current = Math.min(duration, positionRef.current + Math.min(100, now - last) * rate);
        setPosition(positionRef.current);
      }
      last = now;
      frame = requestAnimationFrame(tick);
    };
    frame = requestAnimationFrame(tick);
    return () => { cancelAnimationFrame(frame); for (const element of elements) element.pause(); };
  }, [advancing, activeKey, duration, playing, rate]);

  useEffect(() => {
    for (const { track, run } of activeRuns) {
      const node = media.current.get(track.id);
      if (!node || !run || node.seeking || node.readyState < 2) continue;
      const seconds = Math.max(0, (position - run.start) / 1000);
      if (Math.abs(node.currentTime - seconds) > 0.25) node.currentTime = Math.min(node.duration || seconds, seconds);
    }
  });

  const reload = useCallback(() => {
    if (refresh.current) return refresh.current.promise;
    const controller = new AbortController();
    const promise = Promise.resolve().then(async () => {
      try {
        controller.signal.throwIfAborted();
        const next = await refreshRef.current(Math.floor(positionRef.current), controller.signal);
        controller.signal.throwIfAborted();
        setRefreshError(false);
        return next;
      } catch (error) {
        controller.signal.throwIfAborted();
        if (!revoke(error)) setRefreshError(true);
        throw error;
      } finally {
        if (refresh.current?.controller === controller) refresh.current = null;
      }
    });
    refresh.current = { controller, promise };
    return promise;
  }, [cancelRefresh]);

  useEffect(() => {
    if (outside && !denied) void reload().catch(error => {
      if (error?.name !== "AbortError") setPlaying(false);
    });
  }, [outside, seekVersion, reload, denied]);

  useEffect(() => {
    if (denied) return;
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
  }, [data, reload, denied]);

  const resolve = async (objectId: string, force: boolean) => {
    const current = currentData.current.objects.find(object => object.object_id === objectId);
    const needsRefresh = force || !current?.url || (current.expires_at != null && current.expires_at * 1000 <= Date.now() + 5000);
    const latest = needsRefresh ? (await reload()).objects.find(object => object.object_id === objectId) : current;
    if (!latest?.url || latest.media_validation_status !== "valid") throw new Error("Recording object is unavailable");
    return signedRecordingUrl(latest.url);
  };

  const events = useMemo(() => [
    ...data.annotations.map(note => ({ id: note.annotation_id, atMs: note.at_ms,
      type: "comment" as const, title: note.text, endMs: note.ended_at_ms ?? undefined })),
    ...analysisResultsToItems(data.transcripts, data.findings),
    ...technicalEventsToItems(data.technical_events, {
      startMs: data.interval?.startMs ?? 0, endMs: Math.min(duration, data.interval?.endMs ?? duration),
    }, t),
    ...(data.recovery ?? []).map(item => ({
      id: `recovery:${item.id}`, atMs: item.start_ms, endMs: item.end_ms, sourceId: item.source_id,
      type: "technical" as const, title: t(!item.result || item.result.status === "unavailable" ? "missedCheck" : "serverSample"),
      detail: [item.detector, item.result?.reason, item.result?.partial ? t("partialResult") : undefined,
        item.result?.count == null ? undefined : t("faceCount", { count: item.result.count }),
        item.result?.rule_ids?.length ? item.result.rule_ids.join(", ") : undefined].filter(Boolean).join(" · "),
    })),
    ...data.coverage.filter(range => range.state === "gap").map(range => ({
      id: `gap:${range.source_id}:${range.started_at_ms}`, atMs: range.started_at_ms, endMs: range.ended_at_ms,
      type: "gap" as const, title: t("gap"), sourceId: range.source_id,
    })),
  ].sort((a, b) => a.atMs - b.atMs), [data, duration, t]);
  const hasLegacyContest = Boolean(onContestOpen || contestPanel || contestMarkers.length || score.length);
  const external = dataSources.map(source => {
    const entry = sourceResults.get(source.id);
    const result: SourceResult | undefined = source.data ? { status: "ready", data: source.data }
      : entry?.source === source ? entry.result : undefined;
    return { source, result, data: result?.status === "ready" ? result.data : undefined };
  });
  const currentSource = external.find(item => tab === `data:${item.source.id}`);
  const activeTab = tab === "sources" || (tab === "contest" && hasLegacyContest) || currentSource ? tab : "reports";
  const externalTracks = external.flatMap(({ source, data: loaded }) => loaded?.entries?.length ? [{
    id: source.id, label: source.label, points: loaded.entries.map(entry => ({
      id: entry.id, at: entry.at, title: entry.title,
      kind: entry.kind ?? "event" as const,
    })),
  }] : []);
  const externalSeries = external.flatMap(({ source, data: loaded }) => (loaded?.series ?? [])
    .map(series => ({ ...series, id: `${source.id}:${series.id}` })));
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
    } catch (error) {
      if (!revoke(error)) setMessage(t("noteError"));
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
    setPlaying(true);
  }

  function onShortcut(event: KeyboardEvent<HTMLElement>) {
    if (event.defaultPrevented || event.altKey || event.metaKey || event.ctrlKey || event.shiftKey ||
        !(event.target instanceof HTMLElement) || event.target.closest(
          'button, input, select, textarea, a, [contenteditable], [role="button"], [role="slider"], [role="tab"]',
        )) return;
    switch (event.key.toLowerCase()) {
      case " ":
        if (!event.repeat && duration > 0) togglePlayback();
        break;
      case "m":
        if (!event.repeat) setMuted(value => !value);
        break;
      case "arrowleft":
        seek(positionRef.current - 5000);
        break;
      case "arrowright":
        seek(positionRef.current + 5000);
        break;
      case "home":
        seek(0);
        break;
      case "end":
        seek(duration);
        break;
      default:
        return;
    }
    event.preventDefault();
  }

  function retry(key: string) {
    setReady(previous => ({ ...previous, [key]: false }));
    setFailures(previous => {
      const next = { ...previous };
      delete next[key];
      return next;
    });
  }

  function selectTrack(id: string, enabled: boolean) {
    const run = tracks.find(track => track.id === id)?.runs.find(run => position >= run.start && position < run.end);
    if (run) retry(readyKey(id, run.id));
    setHidden(previous => {
      const next = new Set(previous);
      if (enabled) next.delete(id); else next.add(id);
      return next;
    });
  }

  if (denied) return <p role="alert">{t("denied")}</p>;
  return <section className={styles.workspace} data-inspector-open={inspectorOpen} aria-label={t("recording")}
    tabIndex={0} aria-keyshortcuts="Space ArrowLeft ArrowRight Home End M" onKeyDown={onShortcut}>
    {dataSources.filter(source => source.load && (!source.loadOnOpen || openedSources.has(source.id)))
      .map(source => <SourceLoader key={source.id} source={source} update={updateSource} />)}
    <div className={styles.mediaStage}>
      <div className={styles.mediaDeck} data-multiple={videos.length > 1}
        style={{ "--preview-count": Math.max(1, videos.length - 1) } as CSSProperties}>
        {runs.map(({ track, run }) => {
          const key = run ? readyKey(track.id, run.id) : "";
          const failure = failures[key];
          const label = sourceLabel(track.id);
          return <div key={track.id} className={track.video ? styles.videoTile : styles.audioTile}
            data-primary={track.id === selectedVideo}>
            {run && !failure ? <RecordingMedia key={key} run={run} seekVersion={seekVersion} label={label}
              video={track.video} muted={track.video || muted || !advancing} position={() => positionRef.current}
              resolve={resolve} register={node => {
                if (node) media.current.set(track.id, node); else media.current.delete(track.id);
              }}
              onReady={value => setReady(previous => previous[key] === value ? previous : { ...previous, [key]: value })}
              onFailure={reason => setFailures(previous => ({ ...previous, [key]: reason }))} />
              : track.video && <span className={styles.stageMessage} role="status">{t(failure ?? unavailable(track, position))}</span>}
            {track.video && <div className={styles.videoCaption}>
              <span title={track.id}>{label}</span>
              {track.id !== selectedVideo && <Button size="s" view="normal" onClick={() => setPrimary(track.id)}
                aria-label={t("primary")} title={t("primary")}><Icon data={ArrowsExpand} size={14} /></Button>}
            </div>}
            {track.video && track.ranges.some(range => range.state === "gap"
              && range.started_at_ms <= position && position < range.ended_at_ms)
              && <span className={styles.captureBadge} role="status">
                <Icon data={CircleExclamation} size={14} />{t("gap")}
              </span>}
          </div>;
        })}
        {!videos.length && <div className={styles.stageMessage}>{t("noEvidence")}</div>}
      </div>
      {(refreshError || failed.length > 0 || hidden.size > 0) && <div className={styles.stageStatus}>
        {refreshError && <div role="alert">{t("unavailable")}</div>}
        {failed.map(({ track, run }) => {
          const key = readyKey(track.id, run!.id);
          return <div key={key} role="alert">
            <span>{sourceLabel(track.id)} · {t(failures[key])}</span>
            <Button size="s" onClick={() => retry(key)}>{t("retry")}</Button>
            <Button size="s" onClick={() => selectTrack(track.id, false)}>{t("omitTrack")}</Button>
          </div>;
        })}
        {[...hidden].map(id => <div key={id}>
          <span>{t("excluded")} · {sourceLabel(id)}</span>
          <Button size="s" onClick={() => selectTrack(id, true)}>{t("show")}</Button>
        </div>)}
      </div>}
    </div>
    <aside className={styles.inspector} data-open={inspectorOpen} aria-label={t("openPanel")}>
      <TabProvider value={activeTab} onUpdate={value => {
        if (value === "contest") onContestOpen?.();
        if (value.startsWith("data:")) setOpenedSources(previous => new Set(previous).add(value.slice(5)));
        setTab(value);
      }}>
      <div className={styles.inspectorHeader}>
        <TabList size="m" className={styles.inspectorTabs} aria-label={t("openPanel")}>
          <Tab value="sources">{t("sources")}</Tab>
          <Tab value="reports">{t("reports")}</Tab>
          {hasLegacyContest && <Tab value="contest">{t("contest")}</Tab>}
          {external.map(({ source }) => <Tab key={source.id} value={`data:${source.id}`}>{source.label}</Tab>)}
        </TabList>
        <span className={styles.mobilePanel}>
          <Button size="s" view="flat" onClick={() => setInspectorOpen(false)}
            aria-label={t("closePanel")} title={t("closePanel")}><Icon data={Xmark} size={16} /></Button>
        </span>
      </div>
      <TabPanel value={activeTab} className={styles.inspectorContent}>
        {activeTab === "sources" ? <ul className={styles.streamList}>
          {tracks.map(track => <li key={track.id} className={styles.streamRow}>
            <Switch size="m" checked={!hidden.has(track.id)} disabled={!track.runs.length}
              onUpdate={enabled => selectTrack(track.id, enabled)}>{sourceLabel(track.id)}</Switch>
            {track.id === selectedVideo ? <Text color="secondary" variant="caption-2">{t("primaryStream")}</Text>
              : track.video && !hidden.has(track.id) && <Button size="s" view="flat"
                aria-label={t("primary")} title={t("primary")} onClick={() => setPrimary(track.id)}>
                <Icon data={ArrowsExpand} size={14} />
              </Button>}
          </li>)}
        </ul> : currentSource ? <>
          {currentSource.result?.status === "error" ? <Text as="p" className={styles.panelNote} role="alert">
            {t("sourceUnavailable")}
          </Text> : !currentSource.data ? <Text as="p" className={styles.panelNote} role="status">
            {t("sourceLoading")}
          </Text> : currentSource.data.render ? currentSource.data.render({ position, seek }) : <>
            <ul className={styles.reportList}>
              {currentSource.data.entries?.map(entry => <ReportCard key={entry.id} entry={entry}
                selected={position === entry.at} onSelect={() => seek(entry.at)} />)}
            </ul>
            {!currentSource.data.entries?.length && <Text as="p" className={styles.panelNote}>{t("noReports")}</Text>}
          </>}
        </> : activeTab === "contest" ? contestPanel ?? <ul className={styles.reportList}>
          {contestMarkers.map(({ id, at, title }) => <ReportCard key={id} entry={{ id, at, title }}
            selected={position === at} onSelect={() => seek(at)} />)}
        </ul> : <>
          <div className={styles.reportToolbar}>
            <Select size="s" width="max" label={t("reportType")} value={[filter]} onUpdate={([value]) => setFilter(value ?? "all")}
              options={["all", "comment", "finding", "technical", "transcript", "gap"].map(kind => ({
                value: kind, content: t(kind),
              }))} />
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
            {events.filter(item => filter === "all" || filter === item.type).map(item => <ReportCard key={item.id}
              selected={selected === item.id} onSelect={() => { setSelected(item.id); seek(item.atMs); }}
              entry={{ id: item.id, at: item.atMs, title: item.title, endedAt: item.endMs,
                icon: item.type === "comment" ? "mark" : item.type === "gap" || item.type === "transcript" ? item.type : "event",
                detail: "detail" in item ? item.detail : undefined,
                attribution: "sourceId" in item && item.sourceId ? `${t(item.type)} · ${sourceLabel(item.sourceId)}` : t(item.type),
              }} />)}
          </ul>
          {data.metadataPending && <Text as="p" role="status" className={styles.panelNote}>{t("sourceLoading")}</Text>}
          {!data.metadataPending && !events.length && <Text as="p" className={styles.panelNote}>{t("noReports")}</Text>}
        </>}
      </TabPanel>
      </TabProvider>
    </aside>
    <ProctoringReviewTimeline t={t} duration={duration} position={position} tracks={timelineTracks}
      markers={events.map(item => ({ id: item.id, at: item.atMs, title: item.title,
        kind: item.type === "comment" ? "mark" : item.type === "gap" ? "gap" : "event" }))}
      contestMarkers={contestMarkers} score={score} externalTracks={externalTracks} externalSeries={externalSeries}
      playing={playing} buffering={buffering}
      ready={duration > 0 && tracks.some(track => track.runs.length > 0)}
      onPlay={togglePlayback} onSeek={seek} onReload={() => void reload().then(() => {
        if (Object.keys(failures).length) seek(positionRef.current);
      }).catch(() => {})}
      status={<>
        <Button size="s" view="flat" selected={muted} onClick={() => setMuted(value => !value)}
          aria-label={t("sound")} title={t("sound")}><Icon data={muted ? VolumeXmark : Volume} size={16} /></Button>
        <select className={styles.speedSelect} aria-label={t("speed")} value={rate} onChange={event => setRate(Number(event.currentTarget.value))}>
          {[0.5, 1, 1.5, 2].map(value => <option key={value} value={value}>{value}×</option>)}
        </select>
      </>}
      mobilePanel={<span className={styles.mobilePanel}><Button size="s" view="flat" selected={inspectorOpen}
        aria-expanded={inspectorOpen} aria-label={t("openPanel")} title={t("openPanel")}
        onClick={() => setInspectorOpen(open => !open)}><Icon data={Sliders} size={16} /></Button></span>} />
  </section>;
}
