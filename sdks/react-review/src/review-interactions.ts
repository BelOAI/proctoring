export type TimelineInterval = { startMs: number; endMs: number };

/** Clip an interval to the visible timeline, omitting it when it is wholly offscreen. */
export function clipTimelineInterval(
  interval: TimelineInterval,
  viewportStartMs: number,
  viewportEndMs: number,
): TimelineInterval | undefined {
  if (![interval.startMs, interval.endMs, viewportStartMs, viewportEndMs].every(Number.isFinite)) return undefined;
  const startMs = Math.min(interval.startMs, interval.endMs);
  const endMs = Math.max(interval.startMs, interval.endMs);
  if (endMs < viewportStartMs || startMs > viewportEndMs || viewportEndMs < viewportStartMs) return undefined;
  return {
    startMs: Math.max(viewportStartMs, startMs),
    endMs: Math.min(viewportEndMs, endMs),
  };
}

export type FilterableReviewItem = { type: string; sourceId?: string; atMs: number };

/** Keep the review list and timeline markers consistent with the active filters. */
export function filterReviewItems<T extends FilterableReviewItem>(
  items: readonly T[],
  typeFilter: string,
  sourceFilter: string,
): T[] {
  return items
    .filter(item => (typeFilter === "all" || item.type === typeFilter)
      && (sourceFilter === "all" || !item.sourceId || item.sourceId === sourceFilter))
    .slice()
    .sort((a, b) => a.atMs - b.atMs);
}

/** Normalize a pair of timeline positions so selection works in either direction. */
export function normalizeTimelineInterval(firstMs: number, secondMs: number): TimelineInterval {
  const first = Number.isFinite(firstMs) ? firstMs : 0;
  const second = Number.isFinite(secondMs) ? secondMs : first;
  return { startMs: Math.min(first, second), endMs: Math.max(first, second) };
}

/** Return the adjacent visible item, clamped to the ends of a filtered review list. */
export function adjacentReviewItem<T extends { id: string }>(
  items: readonly T[],
  selectedId: string | null,
  direction: "next" | "previous",
): T | undefined {
  if (!items.length) return undefined;
  const index = items.findIndex(item => item.id === selectedId);
  const nextIndex = direction === "next"
    ? Math.min(items.length - 1, index < 0 ? 0 : index + 1)
    : Math.max(0, index < 0 ? items.length - 1 : index - 1);
  return items[nextIndex];
}

/** Convert a pointer position within a timeline viewport to its recording time. */
export function timelinePositionToMs(clientX: number, left: number, width: number, viewportStartMs: number, viewportDurationMs: number): number {
  if (![clientX, left, width, viewportStartMs, viewportDurationMs].every(Number.isFinite) || width <= 0 || viewportDurationMs < 0) {
    return Math.max(0, Number.isFinite(viewportStartMs) ? viewportStartMs : 0);
  }
  const fraction = Math.max(0, Math.min(1, (clientX - left) / width));
  return viewportStartMs + fraction * viewportDurationMs;
}


/** Each independent clip occupies a half-open interval on the session clock. */
export function playableSegmentAt<T extends {
  startedAtMs: number;
  endedAtMs: number;
  mediaValidationStatus?: string;
}>(segments: readonly T[], atMs: number): T | undefined {
  return segments.find(segment => atMs >= segment.startedAtMs && atMs < segment.endedAtMs
    && (segment.mediaValidationStatus == null || segment.mediaValidationStatus === "valid"));
}

export function clipTimeSeconds(atMs: number, startedAtMs: number, durationSeconds: number): number {
  const target = Math.max(0, (atMs - startedAtMs) / 1000);
  return Number.isFinite(durationSeconds) ? Math.min(target, durationSeconds) : target;
}

export type PlaybackTimelineSegment = {
  id: string;
  startedAtMs: number;
  endedAtMs: number;
  mediaValidationStatus?: "pending" | "valid" | "invalid" | "unavailable" | string;
};

export type PlaybackTimelineSource = {
  id: string;
  segments?: readonly PlaybackTimelineSegment[];
};

export type PlaybackTimelineMapping<S extends PlaybackTimelineSegment = PlaybackTimelineSegment> = {
  sourceId: string;
  requestedAtMs: number;
  /** Session time represented by the selected segment and media offset. */
  atMs?: number;
  segment?: S;
  /** Offset within the independent media object, in seconds. */
  mediaOffsetSeconds?: number;
  status: "mapped" | "gap" | "pending" | "invalid" | "unavailable" | "no-media";
  /** Present for a true gap when a neighboring playable segment was selected. */
  gap?: TimelineInterval;
  clamped: boolean;
};

/**
 * Map a session-clock position independently for every source. Gaps are
 * clamped to the nearest playable segment edge (ties choose the later edge),
 * and remain explicitly marked so callers can explain the seek to users.
 * Segment intervals are half-open: a segment owns [startedAtMs, endedAtMs).
 */
export function mapPlaybackTimeline<S extends PlaybackTimelineSegment>(
  sources: readonly { id: string; segments?: readonly S[] }[],
  sessionTimeMs: number,
): PlaybackTimelineMapping<S>[] {
  const requestedAtMs = Math.max(0, Number.isFinite(sessionTimeMs) ? sessionTimeMs : 0);
  return sources.map((source): PlaybackTimelineMapping<S> => {
    const segments = (source.segments ?? [])
      .filter(segment => Number.isFinite(segment.startedAtMs) && Number.isFinite(segment.endedAtMs)
        && segment.endedAtMs > segment.startedAtMs)
      .slice()
      .sort((a, b) => a.startedAtMs - b.startedAtMs || a.endedAtMs - b.endedAtMs);
    const playable = segments.filter(segment => segment.mediaValidationStatus == null || segment.mediaValidationStatus === "valid");
    const atRequested = playable.find(segment => requestedAtMs >= segment.startedAtMs && requestedAtMs < segment.endedAtMs);
    if (atRequested) return mappingFor<S>(source.id, requestedAtMs, requestedAtMs, atRequested, "mapped", false);

    const covered = segments.find(segment => requestedAtMs >= segment.startedAtMs && requestedAtMs < segment.endedAtMs);
    if (covered) {
      const status: PlaybackTimelineMapping["status"] = covered.mediaValidationStatus === "pending" || covered.mediaValidationStatus === "invalid" || covered.mediaValidationStatus === "unavailable"
        ? covered.mediaValidationStatus
        : "unavailable";
      return { sourceId: source.id, requestedAtMs, status, clamped: false };
    }

    if (!playable.length) {
      return { sourceId: source.id, requestedAtMs, status: segments.length ? "unavailable" : "no-media", clamped: false };
    }

    let previous: S | undefined;
    let next: S | undefined;
    for (const segment of playable) {
      if (segment.endedAtMs <= requestedAtMs) previous = segment;
      if (segment.startedAtMs > requestedAtMs) { next = segment; break; }
    }
    const previousAt = previous?.endedAtMs;
    const nextAt = next?.startedAtMs;
    const useNext = next !== undefined && (previousAt === undefined || nextAt! - requestedAtMs <= requestedAtMs - previousAt);
    const segment = useNext ? next! : previous!;
    const atMs = useNext ? segment.startedAtMs : segment.endedAtMs;
    const gapStart = previousAt ?? requestedAtMs;
    const gapEnd = nextAt ?? requestedAtMs;
    return {
      ...mappingFor<S>(source.id, requestedAtMs, atMs, segment, "gap", true),
      gap: { startMs: gapStart, endMs: gapEnd },
    };
  });
}

function mappingFor<S extends PlaybackTimelineSegment>(
  sourceId: string,
  requestedAtMs: number,
  atMs: number,
  segment: S,
  status: "mapped" | "gap",
  clamped: boolean,
): PlaybackTimelineMapping<S> {
  return {
    sourceId,
    requestedAtMs,
    atMs,
    segment,
    mediaOffsetSeconds: Math.max(0, (atMs - segment.startedAtMs) / 1000),
    status,
    clamped,
  };
}
