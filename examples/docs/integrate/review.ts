import { createProctoringClient } from "@beloai/proctoring-sdk";
import type { CoverageRange, PlaybackItem, ReviewAnnotation } from "@beloai/proctoring-sdk";
import { watchReviewWorkspace } from "@beloai/proctoring-review/review-watcher";
import type { ReviewWorkspaceProps } from "@beloai/proctoring-review";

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

/** Reloads short-lived playback URLs and evolving coverage every five seconds. */
export function watchReview(
  apiOrigin: string,
  reviewerToken: string,
  sessionId: string,
  toWorkspace: (data: Awaited<ReturnType<typeof loadReview>>) => ReviewWorkspaceProps,
  onUpdate: (workspace: ReviewWorkspaceProps) => void,
  onError?: (error: unknown) => void,
) {
  return watchReviewWorkspace(
    async () => toWorkspace(await loadReview(apiOrigin, reviewerToken, sessionId)),
    onUpdate,
    onError,
    5000,
  );
}
