# BeloAI migration runbook

The toolkit starts a new session history. It does not import legacy queues or
recording state. Existing recordings stay in the private archive and are not
dual-written.

## Before integration

1. Complete `docs/migration-baseline.md` against the current worker and client.
   Record observed behavior, gaps, and the owner of each unresolved behavior.
2. Keep fixtures synthetic or sanitized. Do not copy production recordings,
   participant identifiers, authorization tokens or incident diagnostics into
   this repository.
3. Pass the packaged native feasibility gate for each supported OS before
   broad rollout work: multisource capture, system audio, native gaze, on-demand
   live publishing and crash/restart recovery.
4. Deploy a separate replacement release with its own database, keys, bucket
   namespace and LiveKit configuration. Exercise backup/restore and rolling
   schema upgrade in staging.
5. Implement the BeloAI Platform/Hydra entitlement and projection consumer
   against `docs/beloai-integration.md`. Configure the shared consent secret
   and the externally issued, collection-scoped `projection:read` token. Verify
   fresh authorization after a changed entitlement and rejection of
   stale/forged claims, then qualify projection cursor commits against
   PostgreSQL.

## Pilot and switch

1. Build and sign the branded client from immutable toolkit packages. Promote
   through staging and observe capture gaps, local queue age, upload receipts,
   live startup, API latency and support reports.
2. Pilot new sessions with a small eligible cohort. Reconcile every completed
   session's manifest against object checksums and server receipts.
3. Schedule the admission/download-link switch during a recording-free window.
   Point new admissions only at the replacement. Existing sessions remain with
   their original service; never dual-write a recording.
4. During rollback, stop new admissions, restore a compatible replacement
   release and preserve accepted sessions and uploads. Do not route replacement
   sessions to the legacy worker.

## Legacy shutdown and archive

Before shutting down legacy workloads, reconcile all old uploads and local
queues. Preserve private database exports, manifests, object mappings,
transcripts, annotations and integrity metadata alongside the existing R2
evidence. Report unresolved local queues explicitly. Keep historical import
and historical review UI out of toolkit v1.

## Stop conditions

Do not switch while packaged-client parity is unqualified, any accepted upload
cannot be reconciled, rollback has not been exercised, or the operational
observation window required by BeloAI has not completed. Track each condition
with evidence and an owner; a green API health check alone is insufficient.

