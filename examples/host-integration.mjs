import { createProctoringClient } from "@beloai/proctoring-sdk";

function required(name) {
  const value = process.env[name];
  if (!value) throw new Error(`Set ${name} in the host backend environment`);
  return value;
}

function client(tokenName) {
  const origin = required("PROCTORING_API_ORIGIN");
  const token = required(tokenName);
  return createProctoringClient(origin, async () => token);
}

async function review(sessionId) {
  const api = client("PROCTORING_REVIEWER_TOKEN");
  const objects = [];
  const coverage = [];
  const annotations = [];

  let objectCursor;
  do {
    const page = await api.playback(sessionId, objectCursor);
    objects.push(...page.items);
    objectCursor = page.next_object_id;
  } while (objectCursor !== null);

  let coverageCursor = 0;
  do {
    const page = await api.coverage(sessionId, coverageCursor);
    coverage.push(...page.items);
    coverageCursor = page.next_index;
  } while (coverageCursor !== null);

  let annotationCursor = 0;
  do {
    const page = await api.annotations(sessionId, annotationCursor);
    annotations.push(...page.items);
    annotationCursor = page.next_sequence;
  } while (annotationCursor !== null);

  // Playback URLs are bearer-like, short-lived values. Keep stdout private.
  process.stdout.write(`${JSON.stringify({ sessionId, objects, coverage, annotations })}\n`);
}

async function projection(after) {
  const collectionId = required("PROCTORING_COLLECTION_ID");
  const api = client("PROCTORING_PROJECTION_TOKEN");
  const page = await api.changes(collectionId, after);
  process.stdout.write(`${JSON.stringify(page)}\n`);
}

const [command, argument] = process.argv.slice(2);
if (command === "review" && argument) {
  await review(argument);
} else if (command === "projection") {
  const after = Number(argument ?? 0);
  if (!Number.isSafeInteger(after) || after < 0) throw new Error("Cursor must be a non-negative integer");
  await projection(after);
} else {
  console.error("Usage: node host-integration.mjs review <session-uuid> | projection [after-cursor]");
  process.exitCode = 2;
}
