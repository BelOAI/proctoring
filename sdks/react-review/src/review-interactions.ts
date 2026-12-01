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
