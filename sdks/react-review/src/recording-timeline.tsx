"use client";

import {
  ArrowRotateRight, ChevronLeft, ChevronRight, MagnifierMinus, MagnifierPlus, PauseFill, PlayFill,
} from "@gravity-ui/icons";
import { Button, Icon, Text } from "@gravity-ui/uikit";
import { useEffect, useMemo, useRef, useState } from "react";
import type { PointerEvent } from "react";
import { styles } from "./recording-style.js";
import type { Translate } from "./recording-messages.js";
import type { RecordingReviewSeries } from "./recording-data-source.js";

type Span = { start: number; end: number };
type Track = { id: string; label: string; ranges: Span[]; gaps: Span[] };
type Marker = { id: string; at: number; title: string; kind: "event" | "gap" | "mark" | "anchor" | "contest-start" | "contest" | "score"; top?: number };
type ScorePoint = { at: number; value: number };

function timestamp(ms: number) {
  const total = Math.max(0, Math.floor(ms / 1000));
  const minutes = Math.floor(total / 60);
  return `${minutes}:${String(total % 60).padStart(2, "0")}`;
}

function scaleTicks(start: number, end: number, columns: number) {
  const rough = (end - start) / Math.max(1, columns);
  const power = 10 ** Math.floor(Math.log10(Math.max(1, rough)));
  const step = Math.max(1000, ([1, 2, 5, 10].find(n => n * power >= rough) ?? 10) * power);
  const ticks: number[] = [];
  for (let tick = Math.ceil(start / step) * step; tick <= end; tick += step) ticks.push(tick);
  return ticks;
}

export function ProctoringReviewTimeline({
  duration, position, tracks, markers, contestMarkers, score, externalTracks, externalSeries,
  status, playing, buffering, ready, onPlay, onSeek, onReload, mobilePanel, t,
}: {
  duration: number;
  position: number;
  tracks: Track[];
  markers: Marker[];
  contestMarkers: Marker[];
  score: ScorePoint[];
  externalTracks: { id: string; label: string; points: Marker[] }[];
  externalSeries: RecordingReviewSeries[];
  status?: React.ReactNode;
  playing: boolean;
  buffering: boolean;
  ready: boolean;
  onPlay: () => void;
  onSeek: (ms: number) => void;
  onReload: () => void;
  mobilePanel: React.ReactNode;
  t: Translate;
}) {
  const [zoom, setZoom] = useState(1);
  const [windowStart, setWindowStart] = useState(0);
  const [columns, setColumns] = useState(6);
  const [hoverFraction, setHoverFraction] = useState<number | null>(null);
  const ruler = useRef<HTMLDivElement>(null);
  const input = useRef<HTMLInputElement>(null);
  const drag = useRef<number | null>(null);
  const previousPosition = useRef(position);
  const span = Math.max(1, Math.min(duration, Math.max(1500, duration / zoom)));
  const maxStart = Math.max(0, duration - span);
  const clamp = (value: number) => Math.max(0, Math.min(maxStart, value));
  const start = clamp(windowStart);
  const end = start + span;
  const percentage = (ms: number) => (ms - start) / span * 100;
  const ticks = useMemo(() => scaleTicks(start, end, columns), [start, end, columns]);

  useEffect(() => {
    const node = ruler.current;
    if (!node) return;
    const observer = new ResizeObserver(([entry]) => {
      if (entry) setColumns(Math.max(2, Math.floor(entry.contentRect.width / 92)));
    });
    observer.observe(node);
    return () => observer.disconnect();
  }, []);

  useEffect(() => {
    const moved = position !== previousPosition.current;
    previousPosition.current = position;
    if (moved && (position < start || position >= end) && maxStart > 0) {
      setWindowStart(Math.max(0, Math.min(maxStart, position - span * .12)));
    }
  }, [position, start, end, maxStart, span]);

  function zoomTo(next: number) {
    const nextSpan = Math.max(1, Math.min(duration, Math.max(1500, duration / next)));
    const anchor = position >= start && position <= end ? position : (start + end) / 2;
    setWindowStart(Math.max(0, Math.min(duration - nextSpan, anchor - nextSpan / 2)));
    setZoom(next);
  }

  function pointerFraction(event: PointerEvent<HTMLDivElement>) {
    const bounds = ruler.current?.getBoundingClientRect();
    if (!bounds?.width || (drag.current === null && event.clientX < bounds.left)) return null;
    return Math.min(1, Math.max(0, (event.clientX - bounds.left) / bounds.width));
  }

  function scrub(fraction: number) {
    onSeek(Math.min(duration, Math.round((start + span * fraction) / 100) * 100));
  }

  function rulerSeek(value: number) {
    if (value < start || value > end) setWindowStart(clamp(value - span / 2));
    onSeek(value);
  }

  function rangeStyle(range: Span) {
    const left = Math.max(start, range.start);
    const right = Math.min(end, range.end);
    if (left >= right) return undefined;
    return { left: `${percentage(left)}%`, width: `${(right - left) / span * 100}%` };
  }

  function pointTrack(label: string, points: Marker[], fill?: React.ReactNode, hint = label) {
    return <div className={styles.trackRow}>
      <span title={hint}>{label}</span>
      <div className={styles.trackPlot}>
        {ticks.map(tick => <i key={tick} className={styles.gridLine} style={{ left: `${percentage(tick)}%` }} />)}
        {fill}
        {points.filter(point => point.at >= start && point.at <= end).map(point =>
          <button key={point.id} type="button" className={styles.marker} data-kind={point.kind}
            style={{
              left: `${Math.min(99.5, Math.max(.5, percentage(point.at)))}%`,
              top: point.top === undefined ? undefined : `${point.top}%`,
            }} aria-label={point.title} title={point.title}
            onClick={() => rulerSeek(point.at)} />)}
      </div>
    </div>;
  }

  function seriesTrack({ label, points }: RecordingReviewSeries, hint?: string) {
    const sorted = points.filter(point => Number.isFinite(point.at) && Number.isFinite(point.value))
      .sort((a, b) => a.at - b.at);
    if (!sorted.length) return null;
    const min = sorted.reduce((lowest, point) => Math.min(lowest, point.value), 0);
    const max = sorted.reduce((highest, point) => Math.max(highest, point.value), 0);
    const height = (value: number) => (value - min) / (max - min || 1) * 86;
    const fill = sorted.map((point, index) => {
      const style = rangeStyle({ start: point.at, end: sorted[index + 1]?.at ?? duration });
      return style ? <i key={index} className={styles.scoreFill}
        style={{ ...style, height: `${height(point.value)}%` }} /> : null;
    });
    return pointTrack(label, sorted.map((point, index) => ({
      id: String(index), at: point.at, kind: "score",
      title: point.title ?? `${label} · ${point.value}`, top: Math.min(82, 100 - height(point.value)),
    })), fill, hint);
  }

  return (
    <section className={styles.timeline} aria-label={t("timeline")}>
      <div className={styles.timelineToolbar}>
        <Button view="action" size="m" disabled={!ready} onClick={onPlay}
          aria-label={t(playing ? "pause" : "play")} title={t(playing ? "pause" : "play")}>
          <Icon data={playing ? PauseFill : PlayFill} size={16} />
        </Button>
        <div className={styles.timecode}><strong>{timestamp(position)}</strong><span> / {timestamp(duration)}</span></div>
        {status}
        {buffering ? <Text variant="caption-2" color="secondary" role="status">{t("buffering")}</Text> : null}
        <div className={styles.timelineActions}>
          {zoom > 1 ? <>
            <Button size="s" view="flat" aria-label={t("timelineEarlier")} title={t("timelineEarlier")}
              disabled={start <= 0} onClick={() => setWindowStart(clamp(start - span * .75))}><Icon data={ChevronLeft} size={14} /></Button>
            <Button size="s" view="flat" aria-label={t("timelineLater")} title={t("timelineLater")}
              disabled={start >= maxStart} onClick={() => setWindowStart(clamp(start + span * .75))}><Icon data={ChevronRight} size={14} /></Button>
          </> : null}
          <Button size="s" view="flat" aria-label={t("timelineZoomOut")} title={t("timelineZoomOut")}
            disabled={zoom === 1} onClick={() => zoomTo(zoom / 2)}><Icon data={MagnifierMinus} size={16} /></Button>
          <Button size="s" view="flat" aria-label={t("timelineZoomIn")} title={t("timelineZoomIn")}
            disabled={zoom >= 128 || span <= 1500} onClick={() => zoomTo(zoom * 2)}><Icon data={MagnifierPlus} size={16} /></Button>
          <Button size="s" view="flat" aria-label={t("refresh")} title={t("refresh")} onClick={onReload}>
            <Icon data={ArrowRotateRight} size={15} />
          </Button>
          {mobilePanel}
        </div>
      </div>
      <div className={styles.timelineGrid} onPointerDown={event => {
        const fraction = pointerFraction(event);
        if (!event.isPrimary || event.button !== 0 || fraction === null ||
            (event.target instanceof Element && event.target.closest("button"))) return;
        input.current?.focus({ preventScroll: true });
        drag.current = event.pointerId;
        event.currentTarget.setPointerCapture(event.pointerId);
        scrub(fraction);
      }} onPointerMove={event => {
        const fraction = pointerFraction(event);
        if (event.pointerType === "mouse") setHoverFraction(fraction);
        if (drag.current === event.pointerId && fraction !== null) scrub(fraction);
      }} onPointerLeave={() => setHoverFraction(null)} onLostPointerCapture={() => { drag.current = null; }}>
        <div className={styles.rulerRow}>
          <span>{t("timelineTime")}</span>
          <div className={styles.ruler} ref={ruler}>
            {ticks.map(tick => <span key={tick} className={styles.tick}
              data-edge={percentage(tick) < 3 ? "start" : percentage(tick) > 97 ? "end" : undefined}
              style={{ left: `${percentage(tick)}%` }}>
              <span>{timestamp(tick)}</span>
            </span>)}
            <input ref={input} type="range" min={0} max={duration} step={100} value={position}
              aria-label={t("timeline")} aria-valuetext={timestamp(position)} className={styles.keyboardScrubber}
              onChange={event => rulerSeek(Number(event.target.value))} />
          </div>
        </div>
        <div className={styles.timelineTracks}>
          {contestMarkers.length ? pointTrack(t("contestTrack"), contestMarkers) : null}
          {seriesTrack({ id: "score", label: t("scoreTrack"), points: score.map(point => ({
            ...point, title: t("scoreAt", { score: point.value }),
          })) }, t("scoreHint"))}
          {externalTracks.map(track => <div key={track.id}>{pointTrack(track.label, track.points)}</div>)}
          {externalSeries.map(series => <div key={series.id}>{seriesTrack(series)}</div>)}
          {pointTrack(t("reportTrack"), markers.filter(marker => marker.kind !== "mark"))}
          {markers.some(marker => marker.kind === "mark") ? pointTrack(t("marksTrack"),
            markers.filter(marker => marker.kind === "mark")) : null}
          {tracks.map(track => <div key={track.id} className={styles.trackRow}>
            <span title={track.label}>{track.label}</span>
            <div className={styles.trackPlot}>
              {ticks.map(tick => <i key={tick} className={styles.gridLine} style={{ left: `${percentage(tick)}%` }} />)}
              {track.ranges.map(range => {
                const style = rangeStyle(range);
                return style ? <i key={range.start} className={styles.recorded} style={style} /> : null;
              })}
              {track.gaps.map((range, index) => {
                const style = rangeStyle(range);
                return style ? <i key={index} className={styles.captureGap} style={style} /> : null;
              })}
            </div>
          </div>)}
        </div>
        <div className={styles.cursorArea} aria-hidden="true">
          {position >= start && position <= end ?
            <div className={styles.playhead} style={{ left: `${percentage(position)}%` }} /> : null}
          {hoverFraction !== null ? <div className={styles.timelineHover}
            style={{ left: `${hoverFraction * 100}%` }}
            data-edge={hoverFraction < .05 ? "start" : hoverFraction > .95 ? "end" : undefined}>
            <span>{timestamp(start + span * hoverFraction)}</span>
          </div> : null}
        </div>
      </div>
    </section>
  );
}
