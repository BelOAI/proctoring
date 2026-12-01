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

export type ReviewItem = {
  id: string;
  atMs: number;
  endMs?: number;
  type: "finding" | "transcript";
  title: string;
  detail?: string;
  sourceId?: string;
  status?: string;
  provenance?: string;
};

const MAX_FINDING_DETAIL_LENGTH = 1200;

function formatFindingDetails(details: unknown): string | undefined {
  if (details == null) return undefined;
  let serialized: string;
  try {
    const value = typeof details === "string" ? details : JSON.stringify(details);
    if (typeof value !== "string") return undefined;
    serialized = value;
  } catch {
    return "Finding details could not be displayed";
  }
  if (!serialized) return undefined;
  return serialized.length > MAX_FINDING_DETAIL_LENGTH
    ? `${serialized.slice(0, MAX_FINDING_DETAIL_LENGTH)}… (truncated)`
    : serialized;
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
    detail: [item.status, item.finding_type, item.severity, `${item.provenance.component_id} ${item.provenance.component_version}`, item.provenance.model_id && item.provenance.model_version ? `${item.provenance.model_id} ${item.provenance.model_version}` : undefined, formatFindingDetails(item.details)].filter(Boolean).join(" · "),
    sourceId: item.source_id,
    status: item.status,
    provenance: `${item.provenance.component_id} ${item.provenance.component_version}`,
  }));
  return [...transcriptItems, ...findingItems];
}
