import test from "node:test";
import assert from "node:assert/strict";
import { technicalEventsToItems } from "../dist/technical-events.js";

test("technical telemetry stays separate and preserves explicit unavailable state", () => {
  const [item] = technicalEventsToItems([{
    sequence: 9,
    kind: "analysis.gaze",
    occurred_at_ms: 12_345,
    source_id: "camera-1",
    state: "unavailable",
    summary: "Gaze analysis result",
    details: {},
  }]);
  assert.equal(item.type, "technical");
  assert.equal(item.atMs, 12_345);
  assert.equal(item.sourceId, "camera-1");
  assert.equal(item.status, "unavailable");
  assert.match(item.detail, /unavailable/);
});

test("technical finding details render without converting them to human notes", () => {
  const [item] = technicalEventsToItems([{
    sequence: 10,
    kind: "analysis.process_risk",
    occurred_at_ms: 50,
    summary: "Process risk rule matched",
    details: { matches: [{ rule_id: "browser", executable_name: "exam-browser" }] },
  }]);
  assert.equal(item.type, "technical");
  assert.match(item.detail, /browser: exam-browser/);
  assert.notEqual(item.type, "note");
});

test("capture gaps stay visible as technical timeline items", () => {
  const [item] = technicalEventsToItems([{
    sequence: 11,
    kind: "capture.coverage_gap",
    occurred_at_ms: 70,
    summary: "Capture coverage gap",
    details: {},
  }]);
  assert.equal(item.type, "technical");
  assert.equal(item.status, "gap");
  assert.match(item.detail, /gap/);
});

const capacity = (sequence, occurred_at_ms, permitted_through) => ({
  sequence, occurred_at_ms, kind: "analysis.capacity", summary: "Capacity changed", details: { permitted_through },
});

test("analysis intervals follow recording time and remain neutral during staged recovery", () => {
  const items = technicalEventsToItems([
    capacity(1, 1000, "paused"), capacity(2, 3000, "camera"),
    capacity(3, 2000, "lightweight"), capacity(4, 4000, "screen"),
  ], { startMs: 1500, endMs: 5000 });
  const intervals = items.filter(item => item.status === "unavailable").sort((a, b) => a.atMs - b.atMs);
  assert.deepEqual(intervals.map(item => [item.type, item.atMs, item.endMs, item.title]), [
    ["technical", 1500, 2000, "On-device analysis unavailable"],
    ["technical", 2000, 3000, "Camera and screen analysis unavailable"],
    ["technical", 3000, 4000, "Screen analysis unavailable"],
  ]);
  assert.equal(items.at(-1).endMs, undefined);
});

test("open analysis pauses stop at the review boundary or interruption", () => {
  const pause = capacity(1, 1000, "paused");
  const bounds = { startMs: 1200, endMs: 2400 };
  assert.equal(technicalEventsToItems([pause], bounds)[0].endMs, 2400);
  const stopped = { sequence: 2, kind: "capture.interrupted", occurred_at_ms: 1800, summary: "Interrupted", details: {} };
  assert.equal(technicalEventsToItems([pause, stopped], bounds)[0].endMs, 1800);
  const simultaneous = technicalEventsToItems([pause, capacity(2, 1000, "screen")], { startMs: 0, endMs: 2400 });
  assert.equal(simultaneous.length, 1);
  assert.equal(simultaneous[0].status, undefined);
});
