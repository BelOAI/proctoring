type GrantKind = "participant" | "reviewer" | "service";
type Entitlement = {
  id: string;
  kind: GrantKind;
  session_id: string | null;
  collection_id: string;
  scopes: string[];
  recording_deadline: number;
  upload_deadline: number;
  retention_deadline: number;
  capture_policy_version?: number;
  host_reference?: string;
};

/** Build only the entitlement for the authenticated principal's role. */
export function buildAccessTokenClaim(input: {
  kind: GrantKind;
  entitlementId: string;
  collectionId: string;
  assignmentRef?: string;
  sessionId?: string;
  recordingDeadline: number;
  retentionDeadline: number;
}) {
  const uploadDeadline = input.recordingDeadline + 7 * 24 * 60 * 60;
  if (input.retentionDeadline < uploadDeadline) {
    throw new Error("Retention must cover the full upload window");
  }
  const scopes = {
    participant: ["session:create", "session:write", "evidence:write"],
    reviewer: ["review:read", "review:annotate"],
    service: ["projection:read"],
  } satisfies Record<GrantKind, string[]>;
  const grant: Entitlement = {
    id: input.entitlementId,
    kind: input.kind,
    session_id: input.sessionId ?? null,
    collection_id: input.collectionId,
    scopes: scopes[input.kind],
    recording_deadline: input.recordingDeadline,
    upload_deadline: uploadDeadline,
    retention_deadline: input.retentionDeadline,
    ...(input.kind === "participant"
      ? { capture_policy_version: 1, ...(input.assignmentRef ? { host_reference: input.assignmentRef } : {}) }
      : {}),
  };
  return { ext: { proctoring: { schema_version: 1, entitlements: [grant] } } };
}
