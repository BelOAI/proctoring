ALTER TABLE evidence_multipart_uploads
  ADD COLUMN object_key TEXT;

UPDATE evidence_multipart_uploads m
SET object_key = e.object_key
FROM evidence_objects e
WHERE e.session_id = m.session_id AND e.object_id = m.object_id;

ALTER TABLE evidence_multipart_uploads
  ALTER COLUMN object_key SET NOT NULL;
