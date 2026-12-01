ALTER TABLE evidence_objects
  ADD COLUMN media_profile TEXT
  CHECK (media_profile IS NULL OR (
    media_profile = 'fmp4-v1'
    AND content_type IN ('video/mp4', 'audio/mp4')
    AND size_bytes BETWEEN 1 AND 67108864
    AND ended_at_ms - started_at_ms BETWEEN 1 AND 30000
  ));
