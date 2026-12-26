ALTER TABLE evidence_objects ADD COLUMN initialization_bytes bigint
    CHECK (initialization_bytes > 0 AND initialization_bytes < stored_size_bytes);
CREATE INDEX evidence_review_window ON evidence_objects(session_id,source_id,started_at_ms)
    WHERE state='verified' AND media_profile='fmp4-v1';

-- Preserve the submitted timestamp for idempotent replay. Use source coverage
-- timestamps for interruptions, even if the event was reported after restart.
ALTER TABLE session_events
    ADD COLUMN review_start_ms bigint GENERATED ALWAYS AS (
        CASE WHEN event_type IN ('capture.coverage_gap','capture.source_failure','capture.source_unavailable','capture.source_state','capture.interrupted')
                AND payload->>'startedAtMs' ~ '^[0-9]{1,18}$'
             THEN (payload->>'startedAtMs')::bigint
             WHEN event_type='analysis.ocr' AND payload->>'timelineOffsetNs' ~ '^[0-9]{1,18}$'
             THEN greatest(1,(payload->>'timelineOffsetNs')::bigint / 1000000)
             ELSE (extract(epoch FROM occurred_at AT TIME ZONE 'UTC')*1000)::bigint END
    ) STORED,
    ADD COLUMN review_end_ms bigint GENERATED ALWAYS AS (
        CASE WHEN event_type IN ('capture.coverage_gap','capture.source_failure','capture.source_unavailable','capture.source_state','capture.interrupted')
                AND payload->>'endedAtMs' ~ '^[0-9]{1,18}$'
             THEN (payload->>'endedAtMs')::bigint END
    ) STORED;
CREATE INDEX event_review_window ON session_events(session_id, review_start_ms, sequence);
CREATE INDEX gap_review_window ON session_events(session_id,review_end_ms) WHERE review_end_ms IS NOT NULL;
CREATE INDEX evidence_review_end ON evidence_objects(session_id,ended_at_ms);
ALTER TABLE session_manifests ADD COLUMN duration_ms bigint;
UPDATE session_manifests m SET duration_ms=(
    SELECT max((c.item->>'ended_at_ms')::bigint) FROM jsonb_array_elements(m.coverage) c(item)
);
