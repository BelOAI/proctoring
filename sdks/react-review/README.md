# React review components

Install the pinned `@beloai/proctoring-review` and
`@beloai/proctoring-sdk` packages from a matching GitHub Packages release
or release tarballs, when available. From a source checkout, run
`(cd sdks/react-review && npm install && npm pack)` and install the resulting
tarball alongside React 18 or newer and the [TypeScript SDK](../typescript/README.md).

## Load authorized evidence

Run this loader in the host backend using an access token for the current
reviewer. Give the SDK the API origin without `/v1`. Return the prepared
data to the reviewer page using the host's authenticated session.

```ts
import { createProctoringClient, type CoverageRange, type PlaybackItem, type ReviewAnnotation } from "@beloai/proctoring-sdk";

export async function loadRecordingReview(
  apiOrigin: string,
  getReviewerToken: () => Promise<string>,
  sessionId: string,
) {
  const client = createProctoringClient(apiOrigin, getReviewerToken);
  const objects: PlaybackItem[] = [];
  const coverage: CoverageRange[] = [];
  const annotations: ReviewAnnotation[] = [];

  let nextObjectId: string | null = null;
  do {
    const page = await client.playback(sessionId, nextObjectId ?? undefined);
    objects.push(...page.items);
    nextObjectId = page.next_object_id;
  } while (nextObjectId !== null);

  let nextCoverageIndex: number | null = 0;
  do {
    const page = await client.coverage(sessionId, nextCoverageIndex);
    coverage.push(...page.items);
    nextCoverageIndex = page.next_index;
  } while (nextCoverageIndex !== null);

  let nextSequence: number | null = 0;
  do {
    const page = await client.annotations(sessionId, nextSequence);
    annotations.push(...page.items);
    nextSequence = page.next_sequence;
  } while (nextSequence !== null);

  const durationMs = coverage.reduce((end, range) => Math.max(end, range.ended_at_ms), 0);
  return { objects, coverage, annotations, durationMs };
}
```

In the browser, group the playback objects and coverage into timeline sources.

```tsx
import type { CoverageRange, PlaybackItem, ReviewAnnotation } from "@beloai/proctoring-sdk";
import { groupPlaybackObjects, ReviewWorkspace } from "@beloai/proctoring-review";
import "@beloai/proctoring-review/style.css";

type RecordingReviewProps = {
  objects: PlaybackItem[];
  coverage: CoverageRange[];
  annotations: ReviewAnnotation[];
  durationMs: number;
};

export function RecordingReview({ objects, coverage, annotations, durationMs }: RecordingReviewProps) {
  return (
    <ReviewWorkspace
      durationMs={durationMs}
      sources={groupPlaybackObjects(objects, coverage)}
      items={annotations.map((annotation) => ({
        id: annotation.annotation_id,
        atMs: annotation.at_ms,
        endMs: annotation.ended_at_ms ?? undefined,
        type: "note",
        title: annotation.text,
      }))}
    />
  );
}
```

Reload the data when the signed media URLs expire. For writable notes, pass
`onCreateNote` and send its annotation ID and optional inclusive end time
to your authorized backend. Persist them as `annotation_id` and
`ended_at_ms` through the review API and refresh the notes after saving.

## Playback and review controls

The component does not request media URLs or authorize annotation writes.
`createReviewPlayerController` exposes seek, play, pause and playback-rate
controls for embedding custom review workflows. Pass analysis API records in
their wire shape through `transcripts` and `findings`; the workspace keeps these
machine results distinct from human notes, shows explicit failed/unavailable
states and detector provenance, and lets reviewers filter by source. Selecting
an entry seeks all synchronized players to its interval. Selecting
`Mark note interval` and clicking the timeline twice selects an interval; a new
note is anchored at its start, persists the inclusive end time, and leaves the
selection visible.
For keyboard-only review, focus a timeline slider and press Enter at each
endpoint after enabling `Mark note interval`.
Selecting a time-spanning event from the review log also highlights its full
interval on the timeline; source-specific entries appear only on their source
track, while session-wide entries appear on each track.
The timeline legend explains item types and captured, gap, and unavailable
coverage. Coverage gaps, unavailable ranges, and segments still awaiting media
validation remain visible and are not treated as playable media. The resizable
sidebar measures against the workspace container, so the component also works
when embedded in a narrower host layout. Focus the workspace to use Space for play/pause,
Left/Right for five-second seeking, and Shift+Left/Right for ten-second
seeking. Up/Down moves through review items when the workspace or review log
has focus. Inputs, range sliders, and the sidebar resize control keep their own
keyboard behavior; shortcuts do not intercept keys elsewhere on the host page.

`analysisResultsToItems` is also exported when a host needs to combine analysis
records with its own review log before rendering.

See [custom platform integration](../../docs/platform-integration.md) for
reviewer grants and the host workflow.
