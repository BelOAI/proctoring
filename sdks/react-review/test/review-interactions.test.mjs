import test from "node:test";
import assert from "node:assert/strict";
import { adjacentReviewItem, clipTimeSeconds, clipTimelineInterval, filterReviewItems, normalizeTimelineInterval, playableSegmentAt, timelinePositionToMs } from "../dist/review-interactions.js";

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
