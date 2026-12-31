import { defaultTranslate, type Translate } from "./recording-messages.js";

export type ReviewTechnicalEvent = {
  sequence: number;
  kind: string;
  occurred_at_ms: number;
  source_id?: string | null;
  state?: string | null;
  summary: string;
  details: Record<string, unknown>;
};

export type TechnicalReviewItem = {
  id: string;
  atMs: number;
  endMs?: number;
  type: "technical";
  title: string;
  detail: string;
  sourceId?: string;
  status?: string;
};

type Bounds = { startMs: number; endMs: number };

/** Convert server-filtered telemetry into selectable timeline items. */
export function technicalEventsToItems(
  events: ReviewTechnicalEvent[] = [], bounds?: Bounds, t: Translate = defaultTranslate,
): TechnicalReviewItem[] {
  // Events arrive in upload order, which may differ from recording time.
  // Derive the end of each stage before clipping to the displayed interval.
  const until = new Map<number, number>();
  const changes = events.filter(event => ["analysis.capacity", "capture.started",
    "capture.stopped", "capture.interrupted", "capture.deadline_reached"].includes(event.kind))
    .sort((a, b) => a.occurred_at_ms - b.occurred_at_ms || a.sequence - b.sequence);
  for (const [index, change] of changes.entries()) {
    const next = changes[index + 1]?.occurred_at_ms ?? bounds?.endMs;
    if (next != null) until.set(change.sequence, Math.min(next, bounds?.endMs ?? next));
  }
  return events.flatMap<TechnicalReviewItem>(event => {
    if (event.kind === "analysis.capacity") {
      const level = event.details?.permitted_through;
      const label = level === "paused" ? "analysisPaused" : level === "lightweight" ? "cameraScreenPaused"
        : level === "camera" ? "screenPaused" : undefined;
      const atMs = Math.max(event.occurred_at_ms, bounds?.startMs ?? 0);
      const endMs = until.get(event.sequence);
      if (label && endMs != null) {
        if (endMs <= atMs) return [];
        return [{ id: `technical:${event.sequence}`, atMs, endMs, type: "technical",
          title: t(label), detail: t("analysisCapacity"), status: "unavailable" }];
      }
    }
    const details = Object.entries(event.details ?? {}).flatMap(([key, value]) => {
      if (key === "matches" && Array.isArray(value)) {
        return value.slice(0, 64).map(match => {
          if (!match || typeof match !== "object") return "";
          const entry = match as Record<string, unknown>;
          return [entry.rule_id, entry.executable_name].filter((part): part is string => typeof part === "string").join(": ");
        }).filter(Boolean).join(", ");
      }
      if (typeof value === "number" || typeof value === "string" || typeof value === "boolean") return `${key.replaceAll("_", " ")}: ${value}`;
      return [];
    }).filter(Boolean).join(" · ");
    const status = event.state ?? (event.kind === "capture.coverage_gap" ? "gap" : event.kind.endsWith(".unavailable") || event.kind.endsWith(".failure") ? "unavailable" : undefined);
    return {
      id: `technical:${event.sequence}`,
      atMs: event.occurred_at_ms,
      type: "technical" as const,
      title: event.summary || `Technical event: ${event.kind}`,
      detail: [event.kind, status, details].filter(Boolean).join(" · "),
      sourceId: event.source_id ?? undefined,
      status,
    };
  });
}
