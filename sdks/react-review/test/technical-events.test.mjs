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
