import { groupPlaybackObjects, ReviewWorkspace } from "@beloai/proctoring-review";
import type { CoverageRange, PlaybackItem, ReviewAnnotation } from "@beloai/proctoring-sdk";
import "@beloai/proctoring-review/style.css";

type ReviewData = { objects: PlaybackItem[]; coverage: CoverageRange[]; annotations: ReviewAnnotation[] };

/** Receives review data from the host's authenticated backend; no API token enters the browser. */
export function ReviewPage(props: { data: ReviewData; onCreateNote: (atMs: number, text: string, annotationId: string, endedAtMs?: number) => Promise<void> }) {
  const { data } = props;
  const durationMs = data.coverage.reduce((end, range) => Math.max(end, range.ended_at_ms), 0);
  return <ReviewWorkspace durationMs={durationMs} sources={groupPlaybackObjects(data.objects, data.coverage)}
    items={data.annotations.map((note) => ({ id: note.annotation_id, atMs: note.at_ms,
      endMs: note.ended_at_ms ?? undefined, type: "note", title: note.text }))}
    onCreateNote={props.onCreateNote} />;
}
