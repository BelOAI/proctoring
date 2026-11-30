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

/** Convert server-filtered telemetry into selectable timeline items. */
export function technicalEventsToItems(events: ReviewTechnicalEvent[] = []): TechnicalReviewItem[] {
  return events.map(event => {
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
