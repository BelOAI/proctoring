import assert from "node:assert/strict";
import { setImmediate as nextTurn } from "node:timers/promises";
import test from "node:test";
import { watchReviewWorkspace } from "../dist/review-watcher.js";

test("review workspace watcher applies refreshed timeline data and can stop", async () => {
  const pending = {
    durationMs: 2_000,
    sources: [{
      id: "display:1",
      label: "Display",
      kind: "video",
      coverage: [{ source_id: "display:1", started_at_ms: 1, ended_at_ms: 1_000, state: "pending" }],
    }],
    items: [],
  };
  const updates = [];
  let loads = 0;
  const stop = watchReviewWorkspace(
    async () => { loads += 1; return pending; },
    workspace => updates.push(workspace),
    undefined,
    1_000,
  );
  await nextTurn();
  stop();
  assert.equal(loads, 1);
  assert.equal(updates[0].sources[0].coverage[0].state, "pending");
});

test("review workspace watcher bounds its refresh interval", () => {
  assert.throws(() => watchReviewWorkspace(async () => ({}), () => {}, undefined, 999), RangeError);
  assert.throws(() => watchReviewWorkspace(async () => ({}), () => {}, undefined, 60_001), RangeError);
});
