import assert from "node:assert/strict";
import test from "node:test";
import { createProctoringClient, ProctoringApiError } from "../src/index.ts";

const registration = {
  object_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
  source_id: "display:1",
  segment_index: 0,
  started_at_ms: 1_700_000_000_000,
  ended_at_ms: 1_700_000_001_000,
  size_bytes: 4,
  content_type: "application/octet-stream",
  sha256: "a".repeat(64),
  content_md5: "CY9rzUYh03PK3k6DJie09g==",
};

test("API relay must be selected with an explicit HTTPS relay URL", () => {
  assert.throws(() => createProctoringClient(
    "https://proctoring.example",
    async () => "token",
    fetch,
    { uploadTransport: "api_relay" },
  ), /explicit relayBaseUrl/);
  assert.throws(() => createProctoringClient(
    "https://proctoring.example",
    async () => "token",
    fetch,
    { uploadTransport: "api_relay", relayBaseUrl: "http://relay.example/v1" },
  ), /must use HTTPS/);
  assert.throws(() => createProctoringClient(
    "https://proctoring.example",
    async () => "token",
    fetch,
    { relayBaseUrl: "https://relay.example/v1" },
  ), /cannot be configured in direct mode/);
});

test("small relay upload registers opt-in transport and completes through the relay", async () => {
  const requests = [];
  const client = createProctoringClient(
    "https://proctoring.example",
    async () => "session-token",
    async (input, init) => {
      const url = String(input);
      requests.push({ url, init });
      if (url.endsWith("/evidence?transport=api_relay")) {
        return Response.json({ object_id: registration.object_id, state: "uploading", required_headers: {} }, { status: 201 });
      }
      if (url.endsWith("/relay")) return new Response(null, { status: 204 });
      if (url.endsWith("/complete")) {
        return Response.json({
          object_id: registration.object_id,
          state: "verified",
          size_bytes: registration.size_bytes,
          sha256: registration.sha256,
          verified_at: 1_700_000_001,
          media_validation_status: "pending",
          review_status: "pending",
          integrity_verification: null,
        }, { status: 200 });
      }
      throw new Error(`unexpected request: ${url}`);
    },
    { uploadTransport: "api_relay", relayBaseUrl: "https://upload.example/v1" },
  );

  const receipt = await client.uploadEvidence(
    "session-1", "session-token", registration, new Uint8Array([1, 2, 3, 4]).buffer,
  );
  assert.equal(receipt.state, "verified");
  assert.equal(requests[0].url, "https://proctoring.example/v1/sessions/session-1/evidence?transport=api_relay");
  assert.equal(requests[0].init.headers.Authorization, "Bearer session-token");
  assert.equal(requests[1].url, `https://upload.example/v1/sessions/session-1/evidence/${registration.object_id}/relay`);
  assert.equal(requests[1].init.headers.Authorization, "Bearer session-token");
  assert.equal(requests[2].url, `https://proctoring.example/v1/sessions/session-1/evidence/${registration.object_id}/complete`);
});

test("single-object API relay refuses objects above 8 MiB before registration", async () => {
  let requests = 0;
  const client = createProctoringClient(
    "https://proctoring.example",
    async () => "session-token",
    async () => { requests += 1; return Response.json({}); },
    { uploadTransport: "api_relay", relayBaseUrl: "https://upload.example/v1" },
  );
  const oversized = { ...registration, size_bytes: 8 * 1024 * 1024 + 1 };
  await assert.rejects(
    client.uploadEvidence("session-1", "session-token", oversized, new ArrayBuffer(8 * 1024 * 1024 + 1)),
    error => error instanceof ProctoringApiError && error.code === "multipart_required",
  );
  assert.equal(requests, 0);
});

test("multipart API relay preserves session credential and part checksum", async () => {
  let request;
  const client = createProctoringClient(
    "https://proctoring.example",
    async () => "session-token",
    async (input, init) => {
      request = { url: String(input), init };
      return new Response(null, { status: 204 });
    },
    { uploadTransport: "api_relay", relayBaseUrl: "https://upload.example/v1" },
  );
  const result = await client.uploadMultipartPart(
    "session-1", registration.object_id, "session-token", 2, registration.content_md5, new Uint8Array([1, 2, 3, 4]).buffer,
  );
  assert.equal(result.part_number, 2);
  assert.equal(request.url, `https://upload.example/v1/sessions/session-1/evidence/${registration.object_id}/multipart/parts/2/relay`);
  assert.equal(request.init.headers.Authorization, "Bearer session-token");
  assert.equal(request.init.headers["Content-MD5"], registration.content_md5);
});
