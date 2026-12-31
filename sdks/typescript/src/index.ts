import type { components } from "./generated/openapi.js";
export type { components, operations, paths } from "./generated/openapi.js";

export type AdmissionResponse = {
  session_id: string;
  credential: string;
  recording_deadline: number;
  upload_deadline: number;
  capture_policy_version: number;
};
export type SessionStatus = "admitted" | "recording" | "uploading" | "completed" | "revoked";
export type SessionSnapshot = {
  session_id: string;
  status: SessionStatus;
  revision: number;
  capture_status: "pending" | "recording" | "complete" | "failed";
  storage_status: "pending" | "complete";
  media_validation_status: "pending" | "complete" | "failed";
  review_status: "pending" | "in_review" | "complete";
};
export type SessionCapabilities = components["schemas"]["SessionCapabilities"];
export type SessionEvent = {
  sequence: number;
  kind: string;
  occurred_at_ms: number;
  payload: Record<string, unknown>;
};
export type ChangeEvent = { cursor: number; session_id: string; revision: number; event_type: string; payload: Record<string, unknown> };
export type ChangePage = { collection_id: string; items: ChangeEvent[]; next_cursor: number };
export type AuthenticatedWebSocket = Pick<WebSocket, "addEventListener" | "removeEventListener" | "close" | "readyState">;
/** Creates a WebSocket authenticated with an Authorization header, never a URL token. */
export type AuthenticatedWebSocketFactory = (url: string, authorization: string) => AuthenticatedWebSocket;
export type EvidenceRegistration = components["schemas"]["EvidenceRegistration"];
export type EvidenceUpload = components["schemas"]["EvidenceUpload"];
export type EvidenceReceipt = components["schemas"]["EvidenceReceipt"];
export type MultipartPart = components["schemas"]["MultipartPart"];
export type MultipartStatus = components["schemas"]["MultipartStatus"];
export type MultipartPartUpload = components["schemas"]["MultipartPartUpload"];
export type CoverageRange = components["schemas"]["CoverageRange"];
export type SessionManifestRequest = components["schemas"]["SessionManifestRequest"];
export type SessionManifestReceipt = components["schemas"]["SessionManifestReceipt"];
export type ReviewAnnotationCreate = components["schemas"]["ReviewAnnotationCreate"];
export type ReviewAnnotation = components["schemas"]["ReviewAnnotation"];
export type ReviewAnnotationPage = components["schemas"]["ReviewAnnotationPage"];
export type PlaybackItem = components["schemas"]["PlaybackItem"];
export type PlaybackPage = components["schemas"]["PlaybackPage"];
export type CoveragePage = components["schemas"]["CoveragePage"];
export type RetentionStatus = components["schemas"]["RetentionStatus"];
export type AuditEvent = components["schemas"]["AuditEvent"];
export type AuditPage = components["schemas"]["AuditPage"];
export type LiveLeaseRole = components["schemas"]["LiveLeaseGrant"]["role"];
export type LiveLeaseGrant = components["schemas"]["LiveLeaseGrant"];
export type LiveMediaSource = components["schemas"]["LiveMediaSource"];
export type ReviewWindow = components["schemas"]["ReviewWindow"];
export type RecoveryPage = components["schemas"]["RecoveryPage"];
export type ReviewInterval = { startMs: number; endMs: number };
export type RecoveryPolicy = components["schemas"]["RecoveryPolicy"];
export type DevicePolicy = components["schemas"]["DevicePolicy"];
export type LiveMediaPolicy = components["schemas"]["LiveMediaPolicy"];
export type LiveMediaConsentRequest = components["schemas"]["LiveMediaConsentRequest"];
export type LiveMediaConsentReceipt = components["schemas"]["LiveMediaConsentReceipt"];
export type AnalysisProvenance = components["schemas"]["AnalysisProvenance"];
export type TranscriptStatus = components["schemas"]["TranscriptSegmentCreate"]["status"];
export type TranscriptSegmentCreate = components["schemas"]["TranscriptSegmentCreate"];
export type TranscriptSegment = components["schemas"]["TranscriptSegment"];
export type TranscriptPage = components["schemas"]["TranscriptPage"];
export type FindingStatus = components["schemas"]["AutomatedFindingCreate"]["status"];
export type FindingSeverity = NonNullable<components["schemas"]["AutomatedFindingCreate"]["severity"]>;
export type AutomatedFindingCreate = components["schemas"]["AutomatedFindingCreate"];
export type AutomatedFinding = components["schemas"]["AutomatedFinding"];
export type AutomatedFindingPage = components["schemas"]["AutomatedFindingPage"];
export type ReviewTechnicalEvent = components["schemas"]["ReviewTechnicalEvent"];
export type UploadTransport = "direct" | "api_relay";
export type ProctoringClientOptions = {
  /** Defaults to direct object-store upload. API relay must be selected explicitly. */
  uploadTransport?: UploadTransport;
  /** API root for the operator-enabled relay, such as https://upload.example/v1. */
  relayBaseUrl?: string;
};
export type ReviewTechnicalEventPage = components["schemas"]["ReviewTechnicalEventPage"];

export class ProctoringApiError extends Error {
  readonly status: number;
  readonly code: string;

  constructor(status: number, code: string, message: string) {
    super(message);
    this.status = status;
    this.code = code;
  }
}

const MAX_BUFFERED_CHANGE_PAGES = 8;

function parseChangePage(value: unknown, collectionId: string, after: number, limit: number): ChangePage {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new ProctoringApiError(502, "invalid_change_page", "Change feed returned an invalid page");
  }
  const page = value as Partial<ChangePage>;
  if (page.collection_id !== collectionId || !Array.isArray(page.items)
      || !Number.isSafeInteger(page.next_cursor) || (page.next_cursor as number) < after
      || page.items.length > limit || (page.items.length === 0 && page.next_cursor !== after)) {
    throw new ProctoringApiError(502, "invalid_change_page", "Change feed returned an invalid page");
  }
  let cursor = after;
  for (const item of page.items) {
    if (typeof item !== "object" || item === null
        || !Number.isSafeInteger(item.cursor) || item.cursor <= cursor
        || !Number.isSafeInteger(item.revision) || item.revision < 1
        || typeof item.session_id !== "string" || typeof item.event_type !== "string" || !item.event_type || item.event_type.length > 96
        || typeof item.payload !== "object" || item.payload === null || Array.isArray(item.payload)
        || item.cursor > (page.next_cursor as number)) {
      throw new ProctoringApiError(502, "invalid_change_page", "Change feed returned an invalid event cursor or shape");
    }
    cursor = item.cursor;
  }
  return page as ChangePage;
}

async function* changePages(url: string, collectionId: string, after: number, limit: number, token: () => Promise<string>, factory: AuthenticatedWebSocketFactory): AsyncGenerator<ChangePage> {
  const socket = factory(url, `Bearer ${await token()}`);
  const queue: ChangePage[] = [];
  let receivedCursor = after;
  let failure: Error | undefined;
  let closed = socket.readyState >= 2;
  let wake: (() => void) | undefined;
  const signal = () => { const notify = wake; wake = undefined; notify?.(); };
  const onMessage: EventListener = (event) => {
    try {
      const data = (event as MessageEvent).data;
      if (typeof data !== "string") throw new Error("Expected a text change notification");
      const page = parseChangePage(JSON.parse(data), collectionId, receivedCursor, limit);
      if (!page.items.length) throw new ProctoringApiError(502, "invalid_change_page", "Change notifications must contain events");
      if (queue.length >= MAX_BUFFERED_CHANGE_PAGES) {
        failure = new ProctoringApiError(502, "change_feed_overloaded", "Change notifications exceeded the SDK buffer; reconnect from the last committed cursor");
        try { socket.close(1013, "change feed consumer is behind"); } catch { /* connection may already be closed */ }
      } else {
        queue.push(page);
        receivedCursor = page.next_cursor;
      }
    } catch (error) {
      failure = error instanceof Error ? error : new Error("Invalid change notification");
    }
    signal();
  };
  const onError: EventListener = () => { failure = new Error("Change notification WebSocket failed"); signal(); };
  const onClose: EventListener = () => { closed = true; signal(); };
  socket.addEventListener("message", onMessage);
  socket.addEventListener("error", onError);
  socket.addEventListener("close", onClose);
  try {
    while (true) {
      if (failure) throw failure;
      const page = queue.shift();
      if (page) { yield page; continue; }
      if (closed) return;
      await new Promise<void>((resolve) => { wake = resolve; });
    }
  } finally {
    socket.removeEventListener("message", onMessage);
    socket.removeEventListener("error", onError);
    socket.removeEventListener("close", onClose);
    if (socket.readyState < 2) socket.close(1000, "change feed consumer closed");
  }
}

function reviewInterval(interval: ReviewInterval | undefined, max = 3600000) {
  if (!interval) return "";
  const { startMs, endMs } = interval;
  if (!Number.isSafeInteger(startMs) || startMs < 0 || !Number.isSafeInteger(endMs) ||
      endMs <= startMs || endMs - startMs > max) throw new RangeError("Invalid review interval");
  return `&start_ms=${startMs}&end_ms=${endMs}`;
}

export function createProctoringClient(baseUrl: string, hostToken: () => Promise<string>, fetcher: typeof fetch = fetch, options: ProctoringClientOptions = {}) {
  const root = baseUrl.replace(/\/+$/, "") + "/v1";
  const uploadTransport = options.uploadTransport ?? "direct";
  if ((uploadTransport === "api_relay") !== Boolean(options.relayBaseUrl)) {
    throw new TypeError("API relay requires an explicit relayBaseUrl and cannot be configured in direct mode");
  }
  const relayRoot = uploadTransport === "api_relay" ? validateRelayBase(options.relayBaseUrl!) : root;
  async function call<T>(path: string, token: () => Promise<string>, method = "GET", body?: unknown, extraHeaders?: Record<string, string>): Promise<T> {
    const response = await fetcher(root + path, {
      method,
      headers: { Authorization: `Bearer ${await token()}`, ...(body === undefined ? {} : { "Content-Type": "application/json" }), ...extraHeaders },
      ...(body === undefined ? {} : { body: JSON.stringify(body) }),
      cache: "no-store",
    });
    const payload = response.status === 204 ? undefined : await response.json().catch(() => undefined);
    if (!response.ok) {
      const error = payload as { code?: string; message?: string } | undefined;
      throw new ProctoringApiError(response.status, error?.code ?? "request_failed", error?.message ?? "Proctoring request failed");
    }
    return payload as T;
  }
  return {
    admit: (entitlementId: string, idempotencyKey: string, options?: { supportsRequiredLiveViewing?: boolean }) =>
      call<AdmissionResponse>("/sessions/admit", hostToken, "POST", { entitlement_id: entitlementId, idempotency_key: idempotencyKey },
        options?.supportsRequiredLiveViewing ? { "x-proctoring-live-policy": "1" } : undefined),
    session: (sessionId: string, credential: string) => call<SessionSnapshot>(`/sessions/${encodeURIComponent(sessionId)}`, async () => credential),
    capabilities: (sessionId: string, credential: string, mediaProfile?: SessionCapabilities["media_profile"]) =>
      call<SessionCapabilities>(`/sessions/${encodeURIComponent(sessionId)}/capabilities${mediaProfile ? `?media_profile=${encodeURIComponent(mediaProfile)}` : ""}`, async () => credential),
    acquireLiveViewer: (sessionId: string, leaseId: string) =>
      call<LiveLeaseGrant>(`/sessions/${encodeURIComponent(sessionId)}/live-view/leases`, hostToken, "POST", { lease_id: leaseId }),
    renewLiveViewer: (sessionId: string, leaseId: string) =>
      call<LiveLeaseGrant>(`/sessions/${encodeURIComponent(sessionId)}/live-view/leases/${encodeURIComponent(leaseId)}/renew`, hostToken, "POST"),
    releaseLiveViewer: (sessionId: string, leaseId: string) =>
      call<void>(`/sessions/${encodeURIComponent(sessionId)}/live-view/leases/${encodeURIComponent(leaseId)}`, hostToken, "DELETE"),
    reviewWindow: (sessionId: string, interval: ReviewInterval, sourceId?: string) => {
      const query = reviewInterval(interval, 300000).slice(1);
      const source = sourceId ? `&source_id=${encodeURIComponent(sourceId)}` : "";
      return call<ReviewWindow>(`/sessions/${encodeURIComponent(sessionId)}/review/window?${query}${source}`, hostToken);
    },
    recovery: (sessionId: string, interval: ReviewInterval, afterId = 0) => {
      if (!Number.isSafeInteger(afterId) || afterId < 0) throw new RangeError("Invalid recovery cursor");
      return call<RecoveryPage>(`/sessions/${encodeURIComponent(sessionId)}/analysis/recovery?after_id=${afterId}${reviewInterval(interval)}`, hostToken);
    },
    transcripts: (sessionId: string, afterSequence = 0, limit = 100, interval?: ReviewInterval) => {
      if (!Number.isInteger(afterSequence) || afterSequence < 0 || !Number.isInteger(limit) || limit < 1 || limit > 500) throw new RangeError("Invalid transcript cursor or page size");
      return call<TranscriptPage>(`/sessions/${encodeURIComponent(sessionId)}/analysis/transcripts?after_sequence=${afterSequence}&limit=${limit}${reviewInterval(interval)}`, hostToken);
    },
    createTranscript: (sessionId: string, segment: TranscriptSegmentCreate) =>
      call<TranscriptSegment>(`/sessions/${encodeURIComponent(sessionId)}/analysis/transcripts`, hostToken, "POST", segment),
    findings: (sessionId: string, afterSequence = 0, limit = 100, interval?: ReviewInterval) => {
      if (!Number.isInteger(afterSequence) || afterSequence < 0 || !Number.isInteger(limit) || limit < 1 || limit > 500) throw new RangeError("Invalid finding cursor or page size");
      return call<AutomatedFindingPage>(`/sessions/${encodeURIComponent(sessionId)}/analysis/findings?after_sequence=${afterSequence}&limit=${limit}${reviewInterval(interval)}`, hostToken);
    },
    technicalEvents: (sessionId: string, afterSequence = 0, limit = 100, interval?: ReviewInterval) => {
      if (!Number.isInteger(afterSequence) || afterSequence < 0 || !Number.isInteger(limit) || limit < 1 || limit > 500) throw new RangeError("Invalid technical-event cursor or page size");
      return call<ReviewTechnicalEventPage>(`/sessions/${encodeURIComponent(sessionId)}/analysis/events?after_sequence=${afterSequence}&limit=${limit}${reviewInterval(interval)}`, hostToken);
    },
    createFinding: (sessionId: string, finding: AutomatedFindingCreate) =>
      call<AutomatedFinding>(`/sessions/${encodeURIComponent(sessionId)}/analysis/findings`, hostToken, "POST", finding),
    acquireLivePublisher: (sessionId: string, leaseId: string, credential: string) =>
      call<LiveLeaseGrant>(`/sessions/${encodeURIComponent(sessionId)}/live-view/publisher`, async () => credential, "POST", { lease_id: leaseId }),
    consentLiveMediaSource: (sessionId: string, credential: string, request: LiveMediaConsentRequest) =>
      call<LiveMediaConsentReceipt>(`/sessions/${encodeURIComponent(sessionId)}/live-view/consents`, async () => credential, "POST", request),
    revokeLiveMediaConsent: (sessionId: string, source: LiveMediaSource, credential: string) =>
      call<void>(`/sessions/${encodeURIComponent(sessionId)}/live-view/consents/${encodeURIComponent(source)}`, async () => credential, "DELETE"),
    renewLivePublisher: (sessionId: string, leaseId: string, credential: string) =>
      call<LiveLeaseGrant>(`/sessions/${encodeURIComponent(sessionId)}/live-view/publisher/${encodeURIComponent(leaseId)}/renew`, async () => credential, "POST"),
    releaseLivePublisher: (sessionId: string, leaseId: string, credential: string) =>
      call<void>(`/sessions/${encodeURIComponent(sessionId)}/live-view/publisher/${encodeURIComponent(leaseId)}`, async () => credential, "DELETE"),
    events: (sessionId: string, credential: string, events: SessionEvent[]) => call<{ acknowledged_sequence: number }>(
      `/sessions/${encodeURIComponent(sessionId)}/events`, async () => credential, "POST", { events }),
    registerEvidence: (sessionId: string, credential: string, manifest: EvidenceRegistration) =>
      call<EvidenceUpload>(`/sessions/${encodeURIComponent(sessionId)}/evidence${uploadTransport === "api_relay" ? "?transport=api_relay" : ""}`, async () => credential, "POST", manifest),
    uploadEvidence: async (sessionId: string, credential: string, manifest: EvidenceRegistration, bytes: Blob | ArrayBuffer) => {
      const byteLength = bytes instanceof Blob ? bytes.size : bytes.byteLength;
      if (uploadTransport === "api_relay" && (byteLength > 8 * 1024 * 1024 || manifest.size_bytes > 8 * 1024 * 1024)) {
        throw new ProctoringApiError(400, "multipart_required", "API relay single-object uploads are limited to 8 MiB; use the multipart methods");
      }
      const upload = await call<EvidenceUpload>(`/sessions/${encodeURIComponent(sessionId)}/evidence${uploadTransport === "api_relay" ? "?transport=api_relay" : ""}`, async () => credential, "POST", manifest);
      if (upload.state !== "verified") {
        if (uploadTransport === "api_relay") {
          await putRelayBytes(`/sessions/${encodeURIComponent(sessionId)}/evidence/${encodeURIComponent(manifest.object_id)}/relay`, credential, bytes);
        } else {
          if (!upload.upload_url) throw new ProctoringApiError(502, "invalid_upload_grant", "Server omitted the scoped upload URL");
          const sent = await fetcher(upload.upload_url, { method: "PUT", headers: upload.required_headers, body: bytes });
          if (!sent.ok) throw new ProctoringApiError(sent.status, "object_upload_failed", "Evidence bytes were not accepted by object storage");
        }
      }
      return call<EvidenceReceipt>(`/sessions/${encodeURIComponent(sessionId)}/evidence/${encodeURIComponent(manifest.object_id)}/complete`,
        async () => credential, "POST", { sha256: manifest.sha256 });
    },
    startMultipart: (sessionId: string, objectId: string, credential: string) =>
      call<MultipartStatus>(`/sessions/${encodeURIComponent(sessionId)}/evidence/${encodeURIComponent(objectId)}/multipart`, async () => credential, "POST", {}),
    multipartParts: (sessionId: string, objectId: string, credential: string) =>
      call<MultipartStatus>(`/sessions/${encodeURIComponent(sessionId)}/evidence/${encodeURIComponent(objectId)}/multipart`, async () => credential),
    signMultipartPart: (sessionId: string, objectId: string, credential: string, partNumber: number, contentMd5: string) =>
      call<MultipartPartUpload>(`/sessions/${encodeURIComponent(sessionId)}/evidence/${encodeURIComponent(objectId)}/multipart/parts`, async () => credential, "POST", { part_number: partNumber, content_md5: contentMd5 }),
    uploadMultipartPart: async (sessionId: string, objectId: string, credential: string, partNumber: number, contentMd5: string, bytes: Blob | ArrayBuffer) => {
      if (uploadTransport === "api_relay") {
        const response = await fetcher(`${relayRoot}/sessions/${encodeURIComponent(sessionId)}/evidence/${encodeURIComponent(objectId)}/multipart/parts/${partNumber}/relay`, {
          method: "PUT", headers: { Authorization: `Bearer ${credential}`, "Content-MD5": contentMd5 }, body: bytes, cache: "no-store",
        });
        if (!response.ok) {
          const error = await response.json().catch(() => undefined) as { code?: string; message?: string } | undefined;
          throw new ProctoringApiError(response.status, error?.code ?? "multipart_part_failed", error?.message ?? "API relay did not accept the multipart part");
        }
        return { part_number: partNumber, size_bytes: bytes instanceof Blob ? bytes.size : bytes.byteLength };
      }
      const grant = await call<MultipartPartUpload>(`/sessions/${encodeURIComponent(sessionId)}/evidence/${encodeURIComponent(objectId)}/multipart/parts`, async () => credential, "POST", { part_number: partNumber, content_md5: contentMd5 });
      const response = await fetcher(grant.upload_url, { method: "PUT", headers: grant.required_headers, body: bytes });
      if (!response.ok) throw new ProctoringApiError(response.status, "multipart_part_failed", "Object storage did not accept the multipart part");
      return { part_number: partNumber, size_bytes: grant.size_bytes };
    },
    completeMultipart: (sessionId: string, objectId: string, credential: string, sha256: string) =>
      call<EvidenceReceipt>(`/sessions/${encodeURIComponent(sessionId)}/evidence/${encodeURIComponent(objectId)}/multipart/complete`, async () => credential, "POST", { sha256 }),
    abortMultipart: (sessionId: string, objectId: string, credential: string) =>
      call<void>(`/sessions/${encodeURIComponent(sessionId)}/evidence/${encodeURIComponent(objectId)}/multipart`, async () => credential, "DELETE"),
    completeManifest: (sessionId: string, credential: string, manifest: SessionManifestRequest) =>
      call<SessionManifestReceipt>(`/sessions/${encodeURIComponent(sessionId)}/manifest/complete`, async () => credential, "POST", manifest),
    createAnnotation: (sessionId: string, annotation: ReviewAnnotationCreate) =>
      call<ReviewAnnotation>(`/sessions/${encodeURIComponent(sessionId)}/annotations`, hostToken, "POST", annotation),
    annotations: (sessionId: string, afterSequence = 0, limit = 100, interval?: ReviewInterval) =>
      call<ReviewAnnotationPage>(`/sessions/${encodeURIComponent(sessionId)}/annotations?after_sequence=${afterSequence}&limit=${limit}${reviewInterval(interval)}`, hostToken),
    playback: (sessionId: string, afterObjectId?: string, limit = 100) => {
      const cursor = afterObjectId ? `&after_object_id=${encodeURIComponent(afterObjectId)}` : "";
      return call<PlaybackPage>(`/sessions/${encodeURIComponent(sessionId)}/playback?limit=${limit}${cursor}`, hostToken);
    },
    coverage: (sessionId: string, afterIndex = 0, limit = 100) => {
      if (!Number.isInteger(afterIndex) || afterIndex < 0 || !Number.isInteger(limit) || limit < 1 || limit > 500) throw new RangeError("Invalid coverage cursor or page size");
      return call<CoveragePage>(`/sessions/${encodeURIComponent(sessionId)}/coverage?after_index=${afterIndex}&limit=${limit}`, hostToken);
    },
    retention: (sessionId: string) => call<RetentionStatus>(`/sessions/${encodeURIComponent(sessionId)}/retention`, hostToken),
    audit: (sessionId: string, after = 0, limit = 100) => {
      if (after < 0 || !Number.isInteger(after) || limit < 1 || limit > 500 || !Number.isInteger(limit)) throw new RangeError("Invalid audit cursor or page size");
      return call<AuditPage>(`/audit?session_id=${encodeURIComponent(sessionId)}&after=${after}&limit=${limit}`, hostToken);
    },
    revoke: (sessionId: string, reason: string) => call<void>(`/sessions/${encodeURIComponent(sessionId)}/revoke`, hostToken, "POST", { reason }),
    changes: (collectionId: string, after = 0, limit = 100) => {
      if (!Number.isSafeInteger(after) || after < 0 || !Number.isSafeInteger(limit) || limit < 1 || limit > 500) throw new RangeError("Invalid change-feed cursor or page size");
      return call<unknown>(`/changes?collection_id=${encodeURIComponent(collectionId)}&after=${after}&limit=${limit}`, hostToken)
        .then(page => parseChangePage(page, collectionId, after, limit));
    },
    watchChanges: (collectionId: string, factory: AuthenticatedWebSocketFactory, after = 0, limit = 100): AsyncIterable<ChangePage> => {
      if (!Number.isSafeInteger(after) || after < 0 || !Number.isSafeInteger(limit) || limit < 1 || limit > 100) throw new RangeError("Invalid WebSocket change-feed cursor or page size");
      const endpoint = new URL(`${root}/changes/ws`);
      endpoint.protocol = endpoint.protocol === "https:" ? "wss:" : endpoint.protocol === "http:" ? "ws:" : endpoint.protocol;
      endpoint.searchParams.set("collection_id", collectionId);
      endpoint.searchParams.set("after", String(after));
      endpoint.searchParams.set("limit", String(limit));
      return changePages(endpoint.toString(), collectionId, after, limit, hostToken, factory);
    },
  };

  async function putRelayBytes(path: string, credential: string, bytes: Blob | ArrayBuffer) {
    const response = await fetcher(relayRoot + path, {
      method: "PUT", headers: { Authorization: `Bearer ${credential}` }, body: bytes, cache: "no-store",
    });
    if (!response.ok) {
      const error = await response.json().catch(() => undefined) as { code?: string; message?: string } | undefined;
      throw new ProctoringApiError(response.status, error?.code ?? "upload_relay_failed", error?.message ?? "API relay did not accept the evidence bytes");
    }
  }
}

function validateRelayBase(value: string): string {
  let url: URL;
  try { url = new URL(value); } catch { throw new TypeError("API relay base URL is invalid"); }
  const localHttp = url.protocol === "http:" && ["localhost", "127.0.0.1", "[::1]", "::1"].includes(url.hostname);
  if ((url.protocol !== "https:" && !localHttp) || url.username || url.password || url.search || url.hash) {
    throw new TypeError("API relay base URL must use HTTPS and contain no credentials, query, or fragment");
  }
  return value.replace(/\/+$/, "");
}

export type RecordingReviewAccess = {
  session_id: string;
  api_origin: string;
  access_token: string;
  expires_at: number;
  can_comment: boolean;
};

/** A single-recording client. Dispose when the host session or recording changes. */
export type RecordingMediaSnapshot = ReviewWindow & {
  interval: { startMs: number; endMs: number };
  metadataPending: true;
  annotations: [];
  recovery: [];
  transcripts: [];
  findings: [];
  technical_events: [];
  canComment: false;
};

// Keep the requested frame inside every retry. A run of very short segments
// may still exceed the server limit at the smallest span. Surface that error
// rather than truncating evidence or retrying indefinitely.
async function loadReviewWindow(position: number, signal: AbortSignal,
  read: (interval: ReviewInterval) => Promise<ReviewWindow>) {
  for (let span = 300_000; ; span /= 5) {
    signal.throwIfAborted();
    const startMs = Math.max(0, position - span / 5);
    const interval = { startMs, endMs: startMs + span };
    try {
      const media = await read(interval);
      signal.throwIfAborted();
      return { media, interval };
    } catch (error) {
      signal.throwIfAborted();
      if (!(error instanceof ProctoringApiError) || error.status !== 400 ||
          error.code !== "review_window_too_dense" || span <= 480) throw error;
    }
  }
}

export function createRecordingReviewClient(
  sessionId: string,
  issueAccess: (signal: AbortSignal) => Promise<RecordingReviewAccess>,
  fetcher: typeof fetch = fetch,
) {
  const lifetime = new AbortController();
  let access: RecordingReviewAccess | undefined;
  let renewal: Promise<RecordingReviewAccess> | undefined;
  let apiOrigin: string | undefined;
  let checkedAt = 0;

  async function authorize(force = false): Promise<RecordingReviewAccess> {
    lifetime.signal.throwIfAborted();
    if (renewal) return renewal;
    if (!force && access && Date.now() - checkedAt < 240000 && access.expires_at * 1000 - Date.now() > 30_000) return access;
    renewal = issueAccess(lifetime.signal).then(next => {
      lifetime.signal.throwIfAborted();
      const url = new URL(next.api_origin);
      if (next.session_id !== sessionId || url.protocol !== "https:" ||
          url.origin !== next.api_origin || (apiOrigin && apiOrigin !== url.origin) ||
          typeof next.can_comment !== "boolean" || !next.access_token ||
          !Number.isSafeInteger(next.expires_at) || next.expires_at * 1000 <= Date.now() || next.expires_at * 1000 > Date.now() + 900000) {
        throw new Error("Invalid recording review access");
      }
      apiOrigin = url.origin;
      checkedAt = Date.now();
      return access = next;
    }).catch(error => {
      access = undefined;
      throw error;
    }).finally(() => { renewal = undefined; });
    return renewal;
  }

  async function request<T>(
    run: (client: ReturnType<typeof createProctoringClient>) => Promise<T>,
    signal: AbortSignal,
    initial: RecordingReviewAccess,
  ) {
    const call = (grant: RecordingReviewAccess) => run(createProctoringClient(
      grant.api_origin, async () => grant.access_token,
      (input, init) => {
        const url = new URL(String(input));
        if (url.origin !== grant.api_origin) throw new Error("Invalid recording review origin");
        return fetcher(input, { ...init, signal, credentials: "omit", redirect: "error", referrerPolicy: "no-referrer" });
      },
    ));
    signal.throwIfAborted();
    try {
      return await call(initial);
    } catch (error) {
      if (error instanceof ProctoringApiError && error.status === 403 && access === initial) access = undefined;
      if (!(error instanceof ProctoringApiError) || error.status !== 401) throw error;
      signal.throwIfAborted();
      const current = await authorize(access === initial);
      signal.throwIfAborted();
      try { return await call(current); }
      catch (failure) {
        if (failure instanceof ProctoringApiError && [401, 403].includes(failure.status) && access === current) access = undefined;
        throw failure;
      }
    }
  }

  async function pages<T, C extends string | number>(
    read: (cursor: C) => Promise<{ items: T[]; next: C | null | undefined }>,
    first: C,
  ) {
    const result: T[] = [];
    let cursor = first;
    const seen = new Set([cursor]);
    for (let page = 0; page < 201; page++) {
      const { items, next } = await read(cursor);
      if (!Array.isArray(items) || result.length + items.length > 20_000) break;
      result.push(...items);
      if (next == null) return result;
      if (typeof next !== typeof first || seen.has(next) ||
          (typeof next === "number" && (!Number.isSafeInteger(next) || next <= Number(cursor))) ||
          (typeof next === "string" && !next)) break;
      seen.add(next);
      cursor = next;
    }
    throw new Error("Invalid or oversized recording review pages");
  }

  return {
    async load(options: {
      reauthorize?: boolean;
      signal?: AbortSignal;
      positionMs?: number;
      onMedia?: (snapshot: RecordingMediaSnapshot) => void;
    } = {}) {
      const position = options.positionMs ?? 0;
      if (!Number.isSafeInteger(position) || position < 0) throw new RangeError("Invalid review position");
      const batch = new AbortController();
      const parents = [lifetime.signal, ...(options.signal ? [options.signal] : [])];
      const abort = () => batch.abort();
      for (const parent of parents) {
        if (parent.aborted) abort();
        else parent.addEventListener("abort", abort, { once: true });
      }
      try {
        batch.signal.throwIfAborted();
        await authorize(options.reauthorize);
        const read = <T>(run: (client: ReturnType<typeof createProctoringClient>) => Promise<T>) => {
          batch.signal.throwIfAborted();
          if (!access) throw new ProctoringApiError(403, "forbidden", "Recording access has ended");
          return request(run, batch.signal, access);
        };
        // Fetch metadata only for the accepted interval. All five paginated
        // reads share the same bounds and cancellation signal as the preview.
        const { media, interval } = await loadReviewWindow(position, batch.signal,
          range => read(client => client.reviewWindow(sessionId, range)));
        batch.signal.throwIfAborted();
        if (!access) throw new ProctoringApiError(403, "forbidden", "Recording access has ended");
        options.onMedia?.({ ...media, interval, metadataPending: true, annotations: [], recovery: [],
          transcripts: [], findings: [], technical_events: [], canComment: false });
        const [recovery, annotations, transcripts, findings, technical_events] = await Promise.all([
          pages(async (after: number) => {
            const page = await read(client => client.recovery(sessionId, interval, after));
            return { items: page.items, next: page.next_id };
          }, 0),
          pages(async (after: number) => {
            const page = await read(client => client.annotations(sessionId, after, 500, interval));
            return { items: page.items, next: page.next_sequence };
          }, 0),
          pages(async (after: number) => {
            const page = await read(client => client.transcripts(sessionId, after, 500, interval));
            return { items: page.items, next: page.next_sequence };
          }, 0),
          pages(async (after: number) => {
            const page = await read(client => client.findings(sessionId, after, 500, interval));
            return { items: page.items, next: page.next_sequence };
          }, 0),
          pages(async (after: number) => {
            const page = await read(client => client.technicalEvents(sessionId, after, 500, interval));
            return { items: page.items, next: page.next_sequence };
          }, 0),
        ]);
        batch.signal.throwIfAborted();
        return { ...media, interval, recovery, annotations, transcripts, findings, technical_events,
          canComment: access?.can_comment ?? false };
      } finally {
        for (const parent of parents) parent.removeEventListener("abort", abort);
        batch.abort();
      }
    },
    async annotate(annotation: ReviewAnnotationCreate) {
      const grant = await authorize();
      if (!grant.can_comment) throw new ProctoringApiError(403, "forbidden", "Annotation is not allowed");
      return request(client => {
        if (!access?.can_comment) throw new ProctoringApiError(403, "forbidden", "Annotation permission was withdrawn");
        return client.createAnnotation(sessionId, annotation);
      }, lifetime.signal, grant);
    },
    dispose() {
      access = undefined;
      lifetime.abort();
    },
  };
}
