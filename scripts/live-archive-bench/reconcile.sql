-- One row per session. Compare the canonical IDs with client-side receipts.
WITH objects AS (
  SELECT session_id,
         array_agg(object_id ORDER BY object_id) ids,
         bool_and(state='verified' AND media_validation_status='valid'
           AND stored_size_bytes IS NOT DISTINCT FROM size_bytes AND verified_at IS NOT NULL
           AND started_at_ms=1000+segment_index*30000 AND ended_at_ms=started_at_ms+30000
           AND segment_index >= 0 AND segment_index < :batches
           AND source_id IN ('display:0','camera:0','microphone:0')) ok
  FROM evidence_objects GROUP BY session_id
)
SELECT s.id,m.manifest_id,cardinality(o.ids),
       encode(sha256(convert_to(array_to_string(o.ids,','),'UTF8')),'hex'),
       o.ok AND o.ids=m.object_ids AND s.status='completed'
         AND s.capture_status='complete' AND s.storage_status='complete'
         AND s.media_validation_status='complete' AND m.final_event_sequence=3+:batches
         AND m.duration_ms=1000+:batches*30000
FROM sessions s LEFT JOIN session_manifests m ON s.id=m.session_id
LEFT JOIN objects o ON s.id=o.session_id;
