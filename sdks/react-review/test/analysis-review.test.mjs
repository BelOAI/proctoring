import test from "node:test";
import assert from "node:assert/strict";
import { analysisResultsToItems } from "../dist/analysis-review.js";

const provenance = { component_id: "whisper", component_version: "2.1" };

test("transcripts and findings keep machine status, source, interval, and provenance", () => {
  const items = analysisResultsToItems([
    {
      transcript_id: "transcript-1",
      source_id: "microphone-1",
      started_at_ms: 1_000,
      ended_at_ms: 2_000,
      text: "Please read the next question.",
      language: "en",
      status: "complete",
      provenance,
    },
  ], [
    {
      finding_id: "finding-1",
      source_id: "microphone-1",
      started_at_ms: 1_500,
      ended_at_ms: 1_800,
      finding_type: "speech_overlap",
      severity: "medium",
      summary: "Speech overlap detected",
      details: { speakers: 2 },
      status: "detected",
      provenance: { ...provenance, model_id: "overlap-model", model_version: "1" },
    },
  ]);

  assert.equal(items[0].type, "transcript");
  assert.equal(items[0].title, "Please read the next question.");
  assert.equal(items[0].sourceId, "microphone-1");
  assert.equal(items[0].endMs, 2_000);
  assert.match(items[0].detail, /whisper 2.1/);
  assert.equal(items[1].type, "finding");
  assert.equal(items[1].status, "detected");
  assert.equal(items[1].atMs, 1_500);
  assert.match(items[1].detail, /medium/);
  assert.match(items[1].detail, /overlap-model 1/);
  assert.match(items[1].detail, /"speakers":2/);
  assert.notEqual(items[1].type, "note");
});

test("unavailable transcripts and oversized finding details remain explicit and bounded", () => {
  const [transcript, finding] = analysisResultsToItems([
    {
      transcript_id: "transcript-2",
      source_id: "system-audio",
      started_at_ms: 3_000,
      ended_at_ms: 4_000,
      text: "",
      status: "unavailable",
      provenance,
    },
  ], [
    {
      finding_id: "finding-2",
      source_id: "system-audio",
      started_at_ms: 3_000,
      ended_at_ms: 4_000,
      summary: "Details are bounded",
      details: "x".repeat(2_000),
      status: "failed",
      provenance,
    },
  ]);

  assert.equal(transcript.title, "Transcript unavailable");
  assert.equal(transcript.status, "unavailable");
  assert.equal(finding.status, "failed");
  assert.match(finding.detail, /truncated/);
  assert.ok(finding.detail.length < 1_400);
});
