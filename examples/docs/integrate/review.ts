import { createProctoringClient } from "@beloai/proctoring-sdk";
import type { CoverageRange, PlaybackItem, ReviewAnnotation } from "@beloai/proctoring-sdk";

export async function loadReview(apiOrigin: string, reviewerToken: string, sessionId: string) {
  const client = createProctoringClient(apiOrigin, async () => reviewerToken);
  const objects: PlaybackItem[] = [];
  const coverage: CoverageRange[] = [];
  const annotations: ReviewAnnotation[] = [];

  let objectCursor: string | undefined;
  do {
    const page = await client.playback(sessionId, objectCursor);
    objects.push(...page.items);
    objectCursor = page.next_object_id ?? undefined;
  } while (objectCursor);

  let coverageCursor: number | null = 0;
  do {
    const page = await client.coverage(sessionId, coverageCursor ?? 0);
    coverage.push(...page.items);
    coverageCursor = page.next_index;
  } while (coverageCursor !== null);

  let annotationCursor: number | null = 0;
  do {
    const page = await client.annotations(sessionId, annotationCursor ?? 0);
    annotations.push(...page.items);
    annotationCursor = page.next_sequence;
  } while (annotationCursor !== null);
  return { objects, coverage, annotations };
}
