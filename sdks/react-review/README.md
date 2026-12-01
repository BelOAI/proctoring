# React review components

`ReviewWorkspace` is a generic synchronized media and timeline component. Pass
authorized playback sources, time-anchored notes/findings/technical events and
an optional `onCreateNote` callback. It receives the selected start time, note
text, a retry-stable annotation ID, and an optional selected end time. Older
three-argument callbacks remain compatible; interval-aware hosts should persist
`ended_at_ms` through the authorized review API.

```tsx
import { ReviewWorkspace } from "@beloai/proctoring-review";
import "@beloai/proctoring-review/style.css";

<ReviewWorkspace
  durationMs={recording.durationMs}
  sources={authorizedSources}
  items={reviewItems}
  onCreateNote={(atMs, text, annotationId, endedAtMs) =>
    client.createAnnotation(sessionId, { annotation_id: annotationId, at_ms: atMs, ended_at_ms: endedAtMs, text })
  }
/>
```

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

```tsx
<ReviewWorkspace
  durationMs={recording.durationMs}
  sources={authorizedSources}
  items={humanAnnotations.map(annotation => ({
    id: annotation.annotation_id,
    atMs: annotation.at_ms,
    endMs: annotation.ended_at_ms ?? undefined,
    type: "note",
    title: annotation.text,
  }))}
  transcripts={transcriptPage.items}
  findings={findingPage.items}
/>
```

`analysisResultsToItems` is also exported when a host needs to combine analysis
records with its own review log before rendering.

