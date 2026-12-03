import test from "node:test";
import assert from "node:assert/strict";
import { adjacentReviewItem, clipTimeSeconds, clipTimelineInterval, filterReviewItems, mapPlaybackTimeline, normalizeTimelineInterval, playableSegmentAt, timelinePositionToMs } from "../dist/review-interactions.js";

test("timeline intervals normalize either endpoint order and reject non-finite endpoints", () => {
  assert.deepEqual(normalizeTimelineInterval(4_000, 1_000), { startMs: 1_000, endMs: 4_000 });
  assert.deepEqual(normalizeTimelineInterval(1_000, Number.NaN), { startMs: 1_000, endMs: 1_000 });
});

test("review keyboard navigation starts at an edge and stays within the filtered list", () => {
  const items = [{ id: "first" }, { id: "second" }, { id: "third" }];
  assert.equal(adjacentReviewItem(items, null, "next")?.id, "first");
  assert.equal(adjacentReviewItem(items, null, "previous")?.id, "third");
  assert.equal(adjacentReviewItem(items, "first", "previous")?.id, "first");
  assert.equal(adjacentReviewItem(items, "second", "next")?.id, "third");
  assert.equal(adjacentReviewItem([], null, "next"), undefined);
});

test("review filters apply consistently to timeline items and retain session-wide events", () => {
  const items = [
    { id: "finding", type: "finding", sourceId: "camera", atMs: 30 },
    { id: "note", type: "note", sourceId: "camera", atMs: 10 },
    { id: "session-event", type: "technical", atMs: 20 },
    { id: "other-source", type: "finding", sourceId: "microphone", atMs: 40 },
  ];
  assert.deepEqual(filterReviewItems(items, "finding", "camera").map(item => item.id), ["finding"]);
  assert.deepEqual(filterReviewItems(items, "all", "camera").map(item => item.id), ["note", "session-event", "finding"]);
});

test("timeline pointer positions map to viewport time and clamp to its edges", () => {
  assert.equal(timelinePositionToMs(150, 100, 100, 2_000, 10_000), 7_000);
  assert.equal(timelinePositionToMs(50, 100, 100, 2_000, 10_000), 2_000);
  assert.equal(timelinePositionToMs(250, 100, 100, 2_000, 10_000), 12_000);
  assert.equal(timelinePositionToMs(150, 100, 0, 2_000, 10_000), 2_000);
});

test("timeline intervals clip at viewport edges and disappear when fully offscreen", () => {
  assert.deepEqual(clipTimelineInterval({ startMs: 1_000, endMs: 2_000 }, 3_000, 8_000), undefined);
  assert.deepEqual(clipTimelineInterval({ startMs: 9_000, endMs: 10_000 }, 3_000, 8_000), undefined);
  assert.deepEqual(clipTimelineInterval({ startMs: 1_000, endMs: 4_000 }, 3_000, 8_000), { startMs: 3_000, endMs: 4_000 });
  assert.deepEqual(clipTimelineInterval({ startMs: 7_000, endMs: 9_000 }, 3_000, 8_000), { startMs: 7_000, endMs: 8_000 });
  assert.deepEqual(clipTimelineInterval({ startMs: 5_000, endMs: 5_000 }, 3_000, 8_000), { startMs: 5_000, endMs: 5_000 });
  assert.deepEqual(clipTimelineInterval({ startMs: 9_000, endMs: 1_000 }, 3_000, 8_000), { startMs: 3_000, endMs: 8_000 });
});


test("independent clips reset media time and retain gaps and unvalidated intervals", () => {
  const objects = [
    { id: "first", startedAtMs: 1, endedAtMs: 30_001, mediaValidationStatus: "valid" },
    { id: "pending", startedAtMs: 30_001, endedAtMs: 60_001, mediaValidationStatus: "pending" },
    { id: "next", startedAtMs: 75_001, endedAtMs: 90_001, mediaValidationStatus: "valid" },
  ];
  assert.equal(playableSegmentAt(objects, 30_000).id, "first");
  assert.equal(playableSegmentAt(objects, 30_001), undefined);
  assert.equal(playableSegmentAt(objects, 65_000), undefined);
  const next = playableSegmentAt(objects, 75_001);
  assert.equal(next.id, "next");
  assert.equal(clipTimeSeconds(75_001, next.startedAtMs, Number.NaN), 0);
  assert.equal(clipTimeSeconds(79_001, next.startedAtMs, 15), 4);
  assert.equal(clipTimeSeconds(90_001, next.startedAtMs, 14.9), 14.9);
});

test("headless mapper resolves independent 5s and 30s fMP4 objects to stable local offsets", () => {
  const sources = [
    { id: "camera", segments: [
      { id: "camera-5s", startedAtMs: 10_000, endedAtMs: 15_000, mediaValidationStatus: "valid" },
      { id: "camera-30s", startedAtMs: 15_000, endedAtMs: 45_000, mediaValidationStatus: "valid" },
    ] },
    { id: "microphone", segments: [
      { id: "microphone-30s", startedAtMs: 5_000, endedAtMs: 35_000, mediaValidationStatus: "valid" },
    ] },
  ];

  const first = mapPlaybackTimeline(sources, 12_500);
  assert.deepEqual(first.map(item => [item.sourceId, item.segment.id, item.mediaOffsetSeconds, item.status]), [
    ["camera", "camera-5s", 2.5, "mapped"],
    ["microphone", "microphone-30s", 7.5, "mapped"],
  ]);
  const later = mapPlaybackTimeline(sources, 20_000);
  assert.deepEqual(later.map(item => [item.sourceId, item.segment.id, item.mediaOffsetSeconds]), [
    ["camera", "camera-30s", 5],
    ["microphone", "microphone-30s", 15],
  ]);
  // Repeating the same absolute seek does not accumulate offsets across objects.
  assert.deepEqual(mapPlaybackTimeline(sources, 20_000), later);
});

test("segment boundaries are half-open and preserve exact object-local offsets", () => {
  const sources = [{ id: "camera", segments: [
    { id: "first", startedAtMs: 1_000, endedAtMs: 6_000, mediaValidationStatus: "valid" },
    { id: "second", startedAtMs: 6_000, endedAtMs: 36_000, mediaValidationStatus: "valid" },
  ] }];
  const start = mapPlaybackTimeline(sources, 1_000)[0];
  const boundary = mapPlaybackTimeline(sources, 6_000)[0];
  const end = mapPlaybackTimeline(sources, 36_000)[0];
  assert.equal(start.segment.id, "first");
  assert.equal(start.mediaOffsetSeconds, 0);
  assert.equal(boundary.segment.id, "second");
  assert.equal(boundary.mediaOffsetSeconds, 0);
  assert.equal(end.status, "gap");
  assert.equal(end.segment.id, "second");
  assert.equal(end.mediaOffsetSeconds, 30);
});

test("true gaps clamp to the nearest playable edge and remain explicitly reported", () => {
  const sources = [{ id: "camera", segments: [
    { id: "before", startedAtMs: 0, endedAtMs: 5_000, mediaValidationStatus: "valid" },
    { id: "after", startedAtMs: 35_000, endedAtMs: 40_000, mediaValidationStatus: "valid" },
  ] }];
  const tie = mapPlaybackTimeline(sources, 20_000)[0];
  assert.equal(tie.status, "gap");
  assert.equal(tie.clamped, true);
  assert.equal(tie.requestedAtMs, 20_000);
  assert.equal(tie.atMs, 35_000);
  assert.equal(tie.segment.id, "after");
  assert.equal(tie.mediaOffsetSeconds, 0);
  assert.deepEqual(tie.gap, { startMs: 5_000, endMs: 35_000 });
  const nearPrevious = mapPlaybackTimeline(sources, 7_000)[0];
  assert.equal(nearPrevious.segment.id, "before");
  assert.equal(nearPrevious.atMs, 5_000);
  assert.equal(nearPrevious.mediaOffsetSeconds, 5);
  assert.equal(nearPrevious.status, "gap");
});

test("pending or invalid media is reported without seeking into it or another segment", () => {
  const sources = [{ id: "camera", segments: [
    { id: "pending", startedAtMs: 0, endedAtMs: 5_000, mediaValidationStatus: "pending" },
    { id: "valid", startedAtMs: 10_000, endedAtMs: 15_000, mediaValidationStatus: "valid" },
  ] }];
  const pending = mapPlaybackTimeline(sources, 2_000)[0];
  assert.equal(pending.status, "pending");
  assert.equal(pending.segment, undefined);
  assert.equal(pending.mediaOffsetSeconds, undefined);
  const gap = mapPlaybackTimeline(sources, 7_500)[0];
  assert.equal(gap.status, "gap");
  assert.equal(gap.segment.id, "valid");
  assert.equal(gap.atMs, 10_000);
});
